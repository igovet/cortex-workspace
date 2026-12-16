# ACP orchestration

After a pause or restart, the coordinator can load its saved conversation
through a new authenticated channel. The service checks the engine's load
capability and the current model settings. An interrupted load can be retried
against the same session. A confirmed missing session creates a replacement
with a notice in the conversation. A recorded owner interruption of a worker
is distinct from a lost attempt and does not spend the automatic repair budget.

Workers receive recent question and answer pairs in their assignment constraints. Clipped previews are marked incomplete. When verification requires an observation only the owner can make, request it through a structured question. A localized final answer can identify each retained check by its exact name and supply a translated display label.

> Runtime ownership, tool admission and synthesis are grounded in the Rust sources linked below. Detailed behavior without a Rust source or versioned observation remains unverified.

Cortex is the owner of orchestration. Its [native driver](../../../crates/workspace-service/src/native_driver.rs) runs the shared [Core lifecycle](../../../crates/cortex-core/src/lifecycle.rs), and [the tool catalogue](../../../crates/cortex-engine/src/schema.rs) defines the available model operations. The coordinator proposes strategy and assignments; workers solve their assigned work. The runtime validates and executes authorized choices, enforces technical constraints and decides whether the task can complete.
See [verification status](../../project/verification.md) for retained test evidence
and its automated evidence limits.

## Responsibility boundary

When a plan is accepted and there are no outstanding conflicting effects, the
driver can hand off dispatch before the coordinator turn ends. The old turn
cannot amend the accepted plan after handoff.

For recognized single-file checks using `grep`, `wc` or `awk`, the scheduler
can reserve the input separately from unrelated writers. The service streams
the file into a private directory under `.tmp`, checks its digest, runs the
check there and removes the directory. It compares current inputs again before
acceptance. Unknown scopes require a checkout-wide reservation. A changed
input invalidates the affected evidence.

The coordinator chooses the plan, execution mode when supplied, worker roles,
priorities, recovery route and review repairs. Workers diagnose and solve their
assigned problem within their role and declared scope. The reviewer keeps an
independent verdict. The runtime translates accepted plans into scheduled
assignments and applies deterministic compatibility defaults, risk floors and
technical limits; it does not choose a different work strategy when evidence
shows a failure.

The runtime continues to admit tools, enforce permissions and scopes, serialize
conflicting writes, settle processes, persist receipts, recover uncertain
effects, bind evidence to a revision, require independent review and enforce
verification and completion gates. A runtime refusal is a safety result. It is
not a coordinator strategy, a successful verification or an owner decision.
The full next-build qualification remains pending until the checks listed in
the project TODO and verification documents pass.

[Review](../../../crates/cortex-core/src/lifecycle/review.rs) and [verification repair](../../../crates/cortex-core/src/lifecycle/verification_repair.rs) use the same plan scopes. Review repairs preserve dependency order across retained work. Verification uses scope coverage as a diagnostic hint for the coordinator. A retained intermediate result stays in place. A later failed check or environment wait prevents an earlier pass from resolving uncertainty about a command.

On a request for changes, the runtime compares the reviewer’s outcome IDs with the accepted plan. A deferred outcome explicitly marked undelivered and assigned to no execution node goes to the coordinator with the review report. Outcomes scheduled after verification keep their existing order. The coordinator can ask for an owner decision while independent repairs run. If ordinary planning suffices, the turn can end without a question. Once repairs and any open question settle, the coordinator receives the outcome IDs and completed work before another review, scoped to the repair delta ([scoped re-review](#scoped-re-review-after-a-repair-cycle)).

A successful GitHub dispatch records a submission. The workflow’s remote result is a separate observation. For a repeat of the same direct dispatch, the owner sees the earlier receipt and a run ID when the complete, hash-bound output identifies it. A matching watch receipt can also show the exit status and observed step counts. A missing run ID stays unknown. Status reads remain available while deciding whether to dispatch again.

For defect work the coordinator carries the observed failure and expected behavior into the assignment. Investigators trace the cause, implementers repair the responsible component, and independent reviewers check whether the original trigger can recur and whether neighboring valid behavior is preserved. A temporary mitigation is reported as such. An unsuccessful attempt supplies evidence for the next diagnosis.

A test-first baseline (a regression that must fail before the fix) is a node marked `test_first_baseline` (see [test-first baseline nodes](#test-first-baseline-nodes)) whose check passes only when the expected failure holds. Its worker runs the test through the runtime's assertion helper `scripts/expect-failure.sh`, which executes the inner command, requires the expected nonzero exit and the named failure text, prints the retained output, and exits 0 only then; the helper run is an ordinary check, while an inverted inline shell (`! cmd`) or a bare nonzero run is not one. The script exits nonzero when the inner run passes or fails differently, so neither a premature pass nor another failure is accepted. The raw failing run is never the baseline's passed check: the `open_failed_check` refusal names this route. The source fix and the later passing regression stay separate dependent nodes, so the planned sequence needs no coordinator handoff.

## Coordinator decisions

After an accepted plan, Cortex can dispatch ready workers while the planning
turn finishes. In one transaction it checks the exact submission, active owner,
revision, channel and attempt, rules out pending decisions and unsettled effects,
and revokes the old channel's tool authority. The model can finish its reply.
Dispatch still uses the normal workspace, permission and capacity checks.
When the coordinator has attached external tools, dispatch waits for the turn
to finish. A second coordinator turn cannot begin during that handoff.

The coordinator develops the diagnosis, selects an approach, proposes how to divide the work and identifies checks that can demonstrate the result. It can revise a failed assumption, keep completed independent work, and choose a different implementation on the same routes. A consultant supplies advice. The coordinator assesses which recommendations still apply. The runtime validates dependencies and scope, grants access through the existing permission rules, schedules work and requires evidence for review and completion. See [recovery decisions](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder).

Coordinator, worker and reviewer instructions use soft writing guidance to
keep facts, decisions, avoid items, explanations, questions and plan context
concise. They may suggest roughly 12 facts, 8 decisions and 8 avoid items
when those counts fit the task. These are not validation limits: there is no
hard character length for facts, decisions, avoid items or their `why`
explanations, and no count limit for them. The file list retains its explicit
limit of 12 files. Scope continues to define permitted work; context does not
expand it. Technical transport and provisioning bounds still apply, and a
worker can page larger source context with `read_source`.

Dependencies establish required order. Among ready execution steps, a lower
explicit priority goes first, subject to runtime admission. The coordinator can
cap concurrent execution workers, including intermediate reviews, with
`max_parallel_workers`. A limit of one makes execution serial. Active
amendments can change the limit for future claims. Lowering it leaves existing
assignments running and delays new claims until enough slots become free.

## Adaptive orchestration

A request is either asking for an answer (an analysis, an investigation, a reply
text, a check of a server) or for changes (code, files, configuration, a deploy).
An answer can use the Direct route; planned work accepts an optional
`execution_mode` of `fast`, `collaborative` or `deep`, chosen by the coordinator.
When it is absent, the runtime applies the legacy plan-shape fallback. A
requested mode can raise the required depth, while the runtime's risk floor and
the task's previously required depth prevent a plan from reducing it. See
[answer plans](#answer-plans).

A bounded informational answer uses Direct, including a comparison of known
material the coordinator can inspect under its existing read permissions. A
reopened Direct answer can be clarified the same way if the runtime matches
the exact closed answer and finds no plan, worker or attributed write. A Direct
answer does not close the task: it stays [answered](#answered-tasks). Rework of
planned changes requires a fresh plan. A
For plans without an explicit mode, the fallback selects Fast for one ordinary
node, Collaborative for multiple nodes, and Deep for a consultant or high-risk
plan. The high-risk floor includes six or more execution nodes, high-complexity
work, security or database roles/competencies, and sensitive paths. A later plan
may request deeper work but cannot lower an earlier required depth. Depth sets
review and verification expectations; targeted check selection is described in
[task lifecycle](../task-lifecycle/index.md#related-checks-and-early-checks).
A consultation requires a
separate escalation for an unresolved decision or a dedicated recovery step.
The coordinator proposes
executable checks for the affected surfaces.

## Bounded recovery and typed ownership

When a worker reports a failure that belongs to another role, the runtime records
the failed node, assignment and plan revision and opens a dedicated, authenticated
handoff-coordinator turn. Independent ready or running nodes can continue. A
handoff can retry the failed node once within its current scope, including a
repair created by independent review. If the repair needs a write outside that
scope or the node is read-only, the coordinator can record the needed paths
and reason for ordinary planning. An unsupported or repeatedly unsuccessful handoff returns
to the ordinary coordinator recovery path rather than retrying indefinitely. A
handoff turn that ends without the required runtime action is treated as
unsettled, not as success.

Plan outputs are typed and have one owner execution node. Legacy plans with one
producer remain readable through inferred ownership; plans with missing, duplicate
or unknown owners are refused before dispatch. The owning node's assignment brief
contains only its declared output obligations, so a later consumer can depend on a
specific published version rather than on an ambiguous worker report.

Review findings are checked against the task's current nodes and recorded scopes.
A verified earlier writer can identify an unowned repair for replanning.
Otherwise, unknown nodes, missing file targets for source changes and paths outside the assigned scope produce a correctable refusal. A finding about missing execution evidence can identify the assignment that owes the observations. Cross-cutting findings are
allocated to every affected branch; an unassignable finding keeps the task on the
coordinator recovery path with the original verdict retained.

Runtime waits are durable, typed projections (node, plan revision, assignment,
reason, next actor, resume condition and recheck time). They are derived from the
store for capacity, provider limits, owner decisions/questions, file conflicts and
external outages. A restart rereads the projection; it does not replay an unknown
effect or make an unobserved wait look complete.
Workspace presents the detailed wait projection in Work details; the conversation
keeps actionable owner questions and decisions visible without a persistent
technical wait list.

Small current-state read projections are rebuildable caches over the runtime event
log. Each row carries an event watermark. A reader uses it only when the watermark
matches the task's event tail and otherwise falls back to the event log. The
projection cannot accept a result, advance a plan or settle a wait. This keeps a
fast board or worker summary from presenting an older recovery decision as the
current state after reconnect.

A planning submission held for runtime-owned assignment checkout settlement is
also a runtime wait. Ending the coordinator turn on that reply is not a failure
to produce a plan: the driver rechecks the copies without more model turns and
resumes planning after settlement. The ordinary no-progress and consultation
limits still apply to later coordinator turns that make no progress. See
[assignment checkout custody](../workspaces-and-integration/index.md).

`PLAN_ACCEPTED` and `PLAN_AMENDED` record the selected depth. An amended
graph, a replacement plan or newly observed high review risk can raise it.
Newly observed high review risk adds high-risk review guidance and records the
increase in `STRATEGY_ESCALATED`. A smaller later graph preserves the retained
depth. Changed results normally require independent review and final
verification. [Closing after verification](#closing-after-verification) is an
explicit owner decision, not a way to approve new work.

## Review a completed outcome independently

An explicitly bound GitHub issue action can become ready while unrelated execution
continues. Cortex schedules an independent reviewer after the outcome’s producer
settles and the runtime can attribute its changed files. The scoped verdict binds
those exact files, the accepted outcome statement and the producer’s retained
result. An overlapping writer prevents the action. If integration changes a
reviewed byte, Cortex schedules a replacement scoped review before authorizing the
action. Final release review still covers the full result.

## Pipelined node review

Intermediate reviews run only when the coordinator sets
`review_policy.intermediate` to `true`. An outcome with a `ready_action`
requires that choice and receives its own scoped review. Its producer skips
the overlapping node review.

The coordinator can limit intermediate review to execution IDs in
`review_policy.nodes` and update that selection through `steer_plan`.
Omitting the list includes all eligible nodes. An empty list skips optional
node reviews. Narrowing the selection releases unclaimed reviews outside
the list. Active reviews, required action reviews and final review remain.

In a plan with several execution nodes, an accepted node whose changed files the
runtime can attribute is reviewed by an independent reviewer while other nodes are
still executing (`NODE_REVIEW_QUEUED`). The review uses the node's own changed
files, its report and its objective, binds the digest of exactly those files, and
takes a worker slot and the usual write-conflict holds like any other worker. A
node review is queued only when it can run in parallel: the last node to finish
and every node of a single-node plan (Fast) are covered by the final review alone,
so no task is reviewed twice back to back. Review-repair and other runtime-created
nodes are not node-reviewed. The packet of a node review includes the early-check
report of the task (passed, failed or not run, with reasons); it is never a
verification pass.

On a shared checkout, a command or writing turn can observe another worker’s
edits. For the node review, the runtime excludes an observed path outside the
producer’s scope and additional grants only when direct write receipts from
that interval identify one other worker assignment on the same task and
checkout. An earlier write or a private checkout receipt cannot establish
this. Ambiguous changes, the producer’s own direct writes and integrated
files still count. This keeps the review from reserving a sibling’s files
while that sibling is working. Handoff evidence and final review are unchanged.

Before dispatch, the runtime reconciles queued packets for the same accepted
execution. It records `NODE_REVIEW_SUPERSEDED` when it cancels an obsolete
unassigned packet. A running, finished or cancelled review keeps its original
binding and prevents a second dispatch. A new accepted execution of the same
node has its own completion event and can receive its own review. If parallel
work has ended, a matching queued packet keeps its place and any new coverage
falls to final review.

During execution, the scheduler includes queued node reviews when it selects
the next retry deadline and checks whether independent work remains after an
owner stops a worker. It applies the same prerequisites added during execution
and excludes steps waiting on a dependency decision or an external job.
If a writer or pending integration overlaps the review, the scheduler reports
that conflict and checks again before dispatch.

A node review that requests changes retains the producer’s result and report.
The integration reviewer receives the unresolved review reference under
`review_again`. A rejection alone never restarts the producer. When the final
review requests changes, the coordinator can authorize the proposed assignment
of files to current owners or revise the plan. The runtime validates that the
review, plan, scopes and owner input still match before scheduling any repair.

The final review remains mandatory and is the integration review. Its packet adds
`node_reviews`: `retained` lists approved, independent node reviews whose files are
byte-for-byte unchanged since approval (their files carry `node_review_approved`,
and the bytes their reviewer read completely count as already read), and
`review_again` lists nodes whose files changed after approval, nodes run again and
verdicts that were not approvals. The final review still binds every task file and
still reads every predecessor report; it re-reads only files without a retained
approval, and judges the cross-node integration.

## Step size

The coordinator owns step size in the approved next-build target. Each worker session re-reads the task capsule and
reports, so many tiny steps cost more than the work itself. A step is a
coherent deliverable one worker session can finish, and the `plan_submit`
`tasks` description tells the coordinator to split only for independent
parallel work or a different role or access class.

Runtime fusion is opt-in: the submitted plan must set `runtime_fusion` to
`true`. Otherwise nodes remain separate. When enabled, the runtime combines only
compatible nodes after structural validation and before output ownership is
bound. It requires matching role, competencies, access class, routing and
priority; the coordinator's explicit priority therefore remains meaningful
after normalization. The coordinator's submitted nodes remain the default.

At plan acceptance the runtime normalizes the submitted graph
deterministically, after validation has passed and before typed outputs are
bound. It fuses two nodes into one assignment when all of these hold:

- they have the same role, competencies, read-only flag and routing
  (`complexity`, with omitted and `normal` alike, `work_kind`, `provider`,
  `model`) and the same optional priority;
- neither is marked `isolate` (the optional boolean on a `plan_submit` task: the
  coordinator wants that task as its own worker session);
- their combined objectives stay within the 3,500-character limit. The coordinator
  can mark a step that waits for CI or a deployment as `isolate`;
- they deliver the same outcomes, or one or both deliver none, so outcomes stay
  separable for scope reduction, review and completion;
- their declared paths overlap on a specific path (the root scope `.` does not
  count), or one strictly feeds the other: the later node depends only on the
  earlier and nothing else consumes the earlier;
- neither carries required reports, visual evidence or a test-first marker;
- no other dependency path connects them (the merge never creates a cycle), and
  their typed outputs do not collide.

A merged node keeps the upstream id, the union of scope paths, `delivers`,
typed outputs, competencies and `context` (a union that would exceed the
context bounds keeps the nodes apart), the union of outside dependencies, and the
objectives in order. It stands for at most 3 submitted nodes and 8 scope
paths, so merging never builds a giant node. Independent nodes with disjoint
paths stay parallel, nodes of different roles or access classes never merge,
and a node id of the plan in force is never merged, so retained work keeps its
node. Review and verification are runtime-owned and are never merged away.

Fusion never applies to an answer plan, a sprint planning task or a sprint
member with a declared deliverable contract, and never to review or
verification stages (they are runtime-owned and not plan nodes). The fused
objective lists the original steps in order, each under its plan node id, and
the plan's verification still carries every check, so the fused result's
checks include both nodes'. Outcomes stay mapped to the original ids: each
record has `steps` (original node id with its `delivers`), the fused
assignment's brief carries `fused_from.plan_nodes`, and the worker reports each
step under its id. Independent review then reviews the fused result like any
node.

The fusion is recorded: the `PLAN_NODES_FUSED` event and `fused_nodes` in
`PLAN_ACCEPTED` name each fused node and the submitted ids it replaced, and
the `plan_submit` reply carries `nodes_fused_by_runtime`. Depth (Fast,
Collaborative, Deep) is chosen from the plan as submitted, not from the merged
graph.

## Host capability preflight

At service start the runtime probes once whether nested unprivileged sandbox
startup works (an unprivileged `bwrap` that launches a second one; exit code
only) and refreshes it at each task start, caching it with the other host facts
(`nested_sandbox`: `available`, `denied`, `not_installed`; the owner-action
recheck can rerun it by name). The fact is in the coordinator's capsule
(`environment.facts`) and, once observed, `command_run` and `outside_command`
descriptions state it. When it is `denied`, a worker `command_run` that
explicitly starts `bwrap`, `bubblewrap` or `unshare` is refused at once with
`nested_sandbox_unavailable` (no launch, no wasted turn); the capsule's
recovery note tells the planner to leave such checks to `verification`, which
the runtime runs. A suite that starts bubblewrap internally cannot be
recognized from its argv; the host fact and the existing `nested_sandbox_denied`
receipt hint cover it. An unobserved, timed-out or missing probe never routes
anything.

## Worker context and predecessor digest

A worker should know what it needs on its first turn instead of rediscovering
it. Each plan node may carry an optional `context` object, advertised in the
`plan_submit` schema: `files` (path, optional line range, why), `facts`,
`decisions` taken that the worker must respect, and `avoid` (areas not to touch
or explore). The runtime bounds the file list at plan acceptance (12 files)
and refuses an oversize list with `invalid_plan_context`. Prompt guidance may
recommend roughly 12 facts, 8 decisions and 8 avoid items, with concise
explanations, but these are not hard limits: facts, decisions, avoid items and
their `why` text have no hard character-length or item-count limit. The
context carries no authority: the node scope still decides what may change.
Technical transport and provisioning bounds still apply. When context is too
large for a worker's initial brief, the worker can page the source with
`read_source`.

The assignment brief leads with `coordinator_context`, then
`predecessor_digest`, then every other field in key order; the leading part is
identical across retries and refills of one node, which keeps a provider's
prompt-cache prefix intact. The digest is built by the runtime from retained
records for each completed direct predecessor: its summary, outcome, the files
the runtime observed it change (line counts are not recorded; the digest says
so), the checks that did not pass, and the report to read on demand. A digest
never replaces the report and is not a read.

Required reports (`required_reports`) keep their exact read accounting, bound
to the worker's own channel, attempt and report edition. At dispatch the runtime
delivers each whole required report as a runtime-built digest (at most 1 500
characters, with section headings and character ranges) and records a receipt
that counts as reading it, except for the essential sections the digest names;
those pages, and the pages of a plan-specified section, are read for the worker
through `read_report` on its channel and listed in `required_reports_delivered`.
The first `result_submit` therefore does not meet `required_reports_unread`.
Delivery is bounded (16 000 characters of pages); whatever it does not reach
stays listed and required, and the full report text stays available through
`read_report`.

## Size of a worker's first turn

A worker's brief and capsule are bounded so its first turn is fast and cheap
(typically at most 12 KB and 15 KB). The brief delivers the owner's messages
once: the newest three whole, older ones as ids with a one-line summary, a size
and a digest, readable with `read_source` `steering:<id>:constraint`. The
worker capsule does not repeat them: owner messages, constraints, event history,
answered questions and other attempts are ids with one-line summaries; nodes the
worker does not depend on carry status and report ids only; the plan summary
holds the plan in force; the original goal is a preview with a source reference.
A capsule above its typical size drops the sections a worker least needs to
counts and carries `capsule_budget` (`truncated: true`, the original character
count, the dropped sections and where to read them). The worker's own objective
is never reduced.

## Risk-based review

A coordinator plan can contain up to 64 steps. Scheduling counts these steps
separately from the reviewer and the fixes created by a review. A full-size
plan follows the same review, rework and verification cycle as a smaller one.

The runtime classifies the task's attributed paths, plan complexity and visible
change size. Security, permissions, storage migrations, and concurrency paths
raise risk. Large change sets and incomplete change attribution also get the
expanded review. A completely observed docs or test-only change covering
up to four files and 8 KiB of reviewable content gets a
packet limited to the task's paths and at most two change-requesting review
cycles across the lineage. Standard and high-risk review retain the ordinary
cycle limits. High-risk review asks for separate checks of applicable boundary,
failure, rollback and concurrent behavior, plus the integration evidence.
Relevant surrounding files remain available under the existing read policy.
Models can raise the plan's stated complexity. The runtime retains the highest
observed risk across replans and rebindings.

The read-only timing view groups started review cycles by their recorded
risk. Older cycles without a classification appear as unobserved. See
[timing observations](../observability/index.md).

Repair review packets include the outstanding verification commands from earlier attempts. Reviewers check claims about excluded tests against the applicable build configuration or test listing and disclose gaps. Final verification uses its existing command evidence rules.

QA and the coordinator use target-project requirements, executable test configuration
and the observed impact of the change to choose final checks. Include the full
documented suite when a project or owner requirement mandates it or diagnosis
cannot bound the affected behavior and dependencies. A bounded change can use
focused checks with confirmed coverage and explained exclusions. Index hints
and early checks serve as inputs to that decision. The runtime runs every
accepted final verification command and carries forward outstanding obligations
under its existing evidence and authorization rules.

A failed worker check identifies its original command receipt. Retrieve the
recorded argv and working directory from `command_status` or the original
`outside_command` receipt before rerunning it. A bounded shell setup followed by a single check can establish a
passing receipt, including a PATH export followed by `exec` of the check.
Closure still requires the same command identity and a passing run bound to
the submitted checkout or unchanged work set. For an inline shell the runtime
cannot verify as a check, submit the original receipt as failed and describe the
exact exit-zero rerun in the report instead of citing it as passed. The runtime
can close that failure's history, but a separate direct check is needed to
prove the result. Status 1 from a printing grep
or Git grep, ordinary diff, or `git diff --no-index --check` is an
observation. It is neither a pass nor a worker failure that needs repair.
Quiet searches and explicit Git diff assertions keep their exit-status checks.

## Coordinator-authored synthesis

Independent review and final verification remain separate mandatory gates for
changed work. After their first-pass success on the same current digest, the
coordinator submits the final synthesis. Runtime validates the digest, report
bindings, required disclosures and completion conditions, then publishes the
coordinator's result atomically. It does not infer semantic conclusions or
compose a final explanation from worker summaries. Any open evidence gap,
pending decision/input, repair or historical replan returns to the coordinator
with the retained evidence.

The former runtime-composed path remains readable for historical stores and
focused compatibility checks. It is not an implicit production completion route.

## Scoped re-review after a repair cycle

Every review after the first in a task lineage (since the last reopen) is a
re-review. Its packet carries `rereview`:

- `prior_reviews`: the earlier completed change reviews, newest first, with their
  report, verdict and finding count;
- `prior_findings`: the findings of the latest one, each with a stable id
  `<revision>:<review node>:<n>`, which the reviewer confirms as resolved;
- `delta`: the repair delta, every listed required file no earlier review read at
  its current bytes (`reason` `changed_since_review`, `not_reviewed_before`, or
  `previous_finding` for a file a prior finding named), with the SHA-256 the latest
  earlier review was given and the current one, one `digest` over the whole delta,
  `complete` (false when the change set is not fully listed) and the count of
  reviewed, unchanged files.

Delta files carry `repair_delta: true`; files an earlier review read at the same
bytes carry `reviewed_before` and are not reopened. The reviewer reviews the delta
and the code it affects (callers, interfaces, tests and documentation of what
changed). The delta is identified per file by its previous and current hashes;
the packet does not carry the textual diff between the two reviewed states.
`REVIEW_STARTED` records what the review covers in `rereview`
(`prior_reviews`, `prior_findings` ids, `delta_digest`, `delta_paths`,
`delta_complete`); a packet refreshed after a re-binding recomputes it.

A new repair finding whose files are all `reviewed_before` and outside the delta is
late: the code it names passed an earlier review at these exact bytes. Unless the
finding sets `blocking_defect` (`kind` `correctness` or `security`, with
`evidence`), for example a defect the repair exposes in unchanged code, it does
not block. The runtime moves it to the review result's `late_findings`, records
`REVIEW_LATE_FINDINGS` (the late findings, `disposition`, the `rereview` summary)
for the coordinator, whose capsule lists it as a decision, and repairs only the
blocking findings. A re-review whose findings are all late is recorded as an
approval (`verdict` `APPROVE`, `submitted_verdict` `REQUEST_CHANGES`,
`disposition` `approved_with_follow_up`); `result_submit` therefore asks it for
`goal_coverage` like any approval. Evidence findings, findings on unlisted files
and first reviews are never late. A task with late findings keeps the coordinator
reconciliation turn instead of a runtime-composed synthesis.

The obligation is unchanged: the re-review is independent, binds its digest and
must read every delta file; runtime verification runs the plan's full command set
after every approving review, as before. Before this, every repair cycle was
reviewed in full by a new reviewer and each found different problems in code
earlier reviews had passed, so the cycles did not converge (owner store
2026-12-11: twelve plan revisions over eleven hours).

## Review after a replan or reopen

After a worker failure, a replacement plan can retain the original accepted
reports for steps whose definitions and prerequisites are unchanged. The
runtime checks the report, its original attempt and completion, and whether
its checkout settled. When a step depended on a runtime consultation or
diagnosis, Cortex checks that prerequisite in the original revision on
every reuse. A later plan can reference the completed step directly.
It dispatches the remaining work, then gives the
retained reports to a new independent reviewer to check against current
inputs. Worker check receipts, typed outputs and authorized outcome actions
follow their own evidence paths. Runtime verification still runs on the
current plan.

The review packet uses the execution baseline and this task's recorded changes
across plans. For each listed write, it identifies the latest event, node and
revision. A matching SHA-256 confirms the currently observed bytes. A mismatch
calls for a fresh read. A missing comparison or incomplete baseline remains
explicit. The reviewer examines the objective and material changes. The
recorded binding covers required changes and exact input dependencies, or a wider
scope when the evidence requires it. [Review of the task's own changes](#review-of-the-tasks-own-changes)

## Review of the task's own changes

A shared checkout holds other actors' uncommitted work: the owner's edits, other
tasks, other tools. The execution-baseline difference lists all of it, so a
review that had to read every listed file, and a binding to the whole checkout,
were refused or re-bound by changes no worker of the task made (owner store
2026-11-20: a packet of 121 changed files, 83 of them unrelated, three reviews
refused `review_file_coverage_required` for up to 32 unrelated files, and one
`review_project_revision_changed` from an unrelated edit). Review now covers the
task's own changes.

**Attribution.** A file has a writer from this task when:

- a gateway file tool of one of the task's channels wrote, edited, moved or
  deleted it (`NATIVE_PROJECT_WRITTEN`, `NATIVE_PROJECT_CHANGED`, across plans);
- it changed while one of the task's commands ran. Around every writable
  `command_run` and every owner-confirmed `outside_command`, the host lists the
  checkout's dirty deliverable paths before launch and after the process ended
  (`git status --porcelain=v2 -z --untracked-files=all --no-renames`: tracked
  changes and untracked files, never Git-ignored ones, each with its status
  record plus size, mtime, ctime, mode and inode; a folder outside any repository
  is walked instead). Clean files are neither visited nor hashed. The paths whose
  entry differs are recorded on the command's `NATIVE_COMMAND_FINISHED`
  observation (`changed_paths`, `changed_paths_complete`,
  `crates/workspace-service/src/native_change_set.rs`). A read-only `command_run`,
  `project_git` (read-only status, diff and history), a runtime verification run (deliverable
  files mounted read-only) and a payload that provably never started record an
  empty, complete list without listing;
- it changed during a turn of a writing worker whose engine could change files
  without a receipt. The same listings bracket each such turn
  (`NATIVE_WRITER_TURN_STARTED`, `NATIVE_WRITER_TURN_CHANGES`; `NATIVE_TURN_SETTLED`
  carries `writer`). codex-acp (`workspace-write`) and OpenCode can write inside
  their own sandbox without asking, so every writing turn of theirs counts
  (`native_mutation: true`); Claude Code runs with its native shell and file tools
  disallowed and asks for every other tool, so its turn counts only when the
  runtime allowed a request in it other than a Cortex gateway tool or a read.

A dirty-listing change observed in the shared checkout during a command or a
counted turn is a candidate change for that node only within its effective write
scope, including recorded access grants. When that scope covers the whole
checkout, uncertain candidates can still be required. A concurrent write receipt
from another task in the same checkout can exclude a broad-scope candidate
when its hash matches the observed file. The same applies when another
task directly transfers a file from a private worktree during the observed
interval and the integration record matches both the destination checkout
and the current file hash. Partial transfers, merges, conflict resolutions,
recovered intents and files already present provide no such exclusion.
Independent evidence of this task's own writes still counts.
An out-of-scope change with no
confirmed author is disclosed as unresolved. An exact gateway write receipt or a verified private
checkout change gives stronger evidence and is retained even when the shared
listing omits it. The packet records the node in `by` and sets
`required: true` for changes the review must cover.

**Coverage.** `review_coverage_missing_tx` asks only for required files. A
task-file packet drops unrelated checkout changes before it counts, sorts or
slices the list. A changed bound input can still be listed with
`required: false` for context. Context entries never count as missing required
coverage. A listing longer than the packet's 200 entries keeps the task's own
changes first. `more.required` counts
the required files beyond the list, and only those become the `Changed files
beyond the review list` limit. Deletions, ignored files, binary, image and opaque
content and long-line segments keep their existing coverage rules.

For required text files, `review_lines` lists the exact inclusive ranges to
read, including context. Without ranges the reviewer reads the whole file.
Optional `read_windows` group nearby ranges into fewer reads. Lines between
ranges add no coverage obligation and do not count toward the bulk limit.
When space is tight, a coverage page can omit the windows. If the file
changes, the old ranges no longer establish coverage for the new bytes.

Git commands for line ranges share a 10-second deadline and an 8 MiB output
budget per packet. If a command fails or reaches a limit, the runtime discards
its partial output and applies the whole-file coverage and bulk rules to
that file. Packet preparation can read up to 4 GiB per file and 8 GiB
in total. For files over 256 MiB it streams the hash and applies the bulk
rule without computing ranges. Credential files still require the
property-only receipt. If the runtime cannot verify the required bytes,
it withholds the packet and refuses a verdict that needs that refresh with
`review_revision_unavailable`.

**Binding.** The host records the packet's binding with the recorded packet
(`REVIEW_PACKET.binding`, not in the reviewer's brief) before the review starts:

- `{"kind": "task_files", "paths": [...]}` binds required paths and exact
  reported inputs. A literal checkout-relative input from a completed execution
  assignment's scope or recorded check work set binds when the same assignment
  has a complete, observed file read for it. Directory listings, globs and
  incidental reads do not add dependencies. These input files participate in
  drift detection without acquiring write attribution or mandatory changed-file
  coverage. `REVIEW_STARTED`
  (`binding: "task_files"`), each re-binding, the verdict's `review_digest` and
  final verification and completion bind a digest of those paths' current states
  only: content hash and mode, link target or `absent`, identified by the host at
  each observation (`EvidenceSnapshot.task_files`; past a 256 MiB hashing budget a
  file is identified by its metadata including ctime). A file too large for
  the remaining budget skips hashing. Bytes read during an unsuccessful
  attempt still count toward the budget. An edit of a bound file,
  by anyone, still refuses the verdict with `review_project_revision_changed` and
  re-binds, and after approval still refuses verification with
  `verification_review_revision_changed` and schedules a fresh review. An edit of
  any other file neither refuses nor re-binds a review and does not invalidate an
  approval or a verification. A bound file whose state the host did not supply
  makes the binding unavailable (`review_revision_unavailable`), never satisfied.
- `{"kind": "task_files", "scope": "declared_scopes", "scopes": [...], "paths":
  [...], "reason": ...}`: when attribution is incomplete (reasons below), the
  task's attributed files and literal read dependencies plus every file under
  the effective execution scopes, as present at packet time or at the execution
  baseline. Investigation-only reviews also use this binding when an observed
  scope can be bounded. The digest,
  re-binding and verification rules are those of the task-file binding above: a
  change of any of these files refuses the verdict with
  `review_project_revision_changed` and re-binds, while another task's edits
  outside the declared scopes no longer do (owner store 2026-12-10: 14 such
  refusals in two days, one discarding a clean review of an Android task because
  another task edited other files of the same project). Such a refusal without a
  writer of this task since the review bound is charged to the runtime
  (`drift: "external"`), as for the whole-checkout binding.
- `{"kind": "checkout", "reason": ...}`: the whole checkout, exactly as before.
  This is the conservative fallback when attribution is incomplete and no narrower
  declared set exists: no current manifest, a node that declared no scope or the
  whole project (`.`), or more than 20,000 files under the scopes. Broad
  investigation reviews and private handoff reviews can require this binding.
  Attribution is
  incomplete for a command
  or counted turn since the baseline without a complete change record (a receipt
  or turn from an earlier build, `command_without_change_record`,
  `turn_without_change_record`; a listing that failed, `listing_failed`, or
  exceeded its bounds, `too_many_paths` at 200,000 dirty paths or 64 MiB of
  listing, `too_many_changed_paths` past 5,000 changed paths in one run; a nested
  checkout, `nested_checkout`; a run settled without listings after a restart,
  `settled_without_listing`; an unknown outcome, `outcome_unknown`,
  `turn_outcome_unknown`; a command or turn started and never settled,
  `command_unsettled`, `turn_unsettled`). The packet then sets
  `changed_files.attribution_complete: false` with `attribution.reason`. The
  required set is derived from recorded changes and the candidates retained by
  the effective scope. Out-of-scope observations with no confirmed author
  are disclosed as unverified, independently of the files the review binds.
  An unsettled command or turn must still pass the ordinary reconciliation gates.
  A task-file
  set past 20,000 paths also binds the whole checkout (`too_many_task_files`) while
  requiring only the task's files. A packet recorded by an earlier build has no
  binding and binds the whole checkout.

`REVIEW_STARTED` and each re-binding record what the digest covers as
`binding_scope`: `task_files`, `declared_scopes` or `checkout`.

Verification compares the same binding: `VERIFICATION_PASSED.revision_digest` and
each runtime check's `revision_digest` are the approving review's binding, and
`checkout_digest` records the whole checkout the commands ran in (it is what a
worker's check receipt, the presented result identity and an owner's check rerun
compare). The runtime still runs the plan's verification commands against the
real checkout, so a breakage another actor's change causes still fails there.
Verification is invalidated (`VERIFICATION_REVISION_CHANGED`, the task returns to
review) only when the approving review's binding changed: with a task-file or
declared-scope binding (`binding.scope: "declared_scopes"`), another task's edit
outside the bound files neither refuses verification nor sends the task back to
review, while an edit of a bound file still does.

The raw runtime command event binds owner reruns to the checkout digest
observed before and after the command. An immutable snapshot must also carry
that digest. A stopped check can therefore be rerun while a task awaits the
owner, with its exact argv and source. A changed checkout or superseded check
receipt makes the rerun request stale.

Approval binds the reviewed changes and exact read dependencies. Runtime
verification records whether the plan's commands passed on the checkout
observed for the run, which can contain unrelated concurrent changes. A path
changed and restored to the same status record and metadata
within one run, a Git-ignored file and the inside of a nested checkout are
invisible (a nested checkout makes the record incomplete); between two turns of a
writing worker no listing runs, so an engine-native background process that
outlives its turn and changes a file before the next turn is not attributed.
Very large dirty checkouts make attribution incomplete rather than slow: past the
listing bounds above the review falls back to the whole checkout, and an
observation of the whole checkout keeps its own bounds.

**Scheduling leases.** Before a review enters and until its verdict commits,
the scheduler leases the literal checkout-relative paths in a complete,
authoritative review-file binding, including its exact input dependencies. Tasks
with disjoint review inputs can proceed in parallel. When attribution is incomplete,
or a legacy review has no file-level binding, the lease covers the effective
execution scopes (a pattern cut back to its literal directory) until the recorded packet
binds the files under them; from then on the lease covers those files. It covers
the checkout root only when no narrower set exists (a node declared no scope or the
whole project, or a pattern has no literal directory). A reviewer waiting for
admission normally waits for writers under that set. After a private snapshot
is rejected or external drift exhausts the review budget, live review can
still proceed alongside a disjoint writer if the exact lease is known and
nonempty. A fallback without that exact lease waits for the checkout's writers
to finish. Runtime
verification and reconciliation keep their full-checkout hold because their
commands and evidence can depend on the whole project. A plan using only the
explicit offline container route can verify a sealed snapshot while a live writer
continues. Canonical reconciliation still requires the full checkout hold and
exact source match. [Shared offline verification](../../project/shared-verification.md)

An eligible writer from another ordinary
Workspace task can start in a temporary Git worktree while the shared checkout
is held. On its next scheduling pass, Workspace also reconsiders tasks that
were already waiting for file access. The isolated writer starts from the
shared commit and a snapshot of supported uncommitted files, including files
outside its write scope that it may need to read. Dirty input count and total
size do not gate scheduling. The writer retains its declared scope. The
destination lease is checked again before integration, so starting the writer
leaves the files under review or verification intact. When a canonical writer
starts first, Workspace can admit an eligible independent reviewer in a
read-only Git snapshot. The same applies when another task holds a running writer
in the shared checkout even though its scope does not overlap the reviewed files:
the reviewer then reads the reviewed state frozen at review start, and its file
reads, searches and Git diffs never see the other task's later edits. The final
review binding must still match the intended checkout before verification or
acceptance can rely on it. A worker in its own isolated checkout is not held behind
an owner file lease of the canonical checkout; its integration checks the lease
again before applying.

The snapshot is a private copy of the project's Git-visible files and its index,
recorded with a digest of every copied file (`REVIEW_WORKTREE_BOUND`). A review
that runs in it never takes the write holds of other tasks and never waits for
their writers. Capture does not need the project to stand still. A file another
writer changes while it is copied is read again, and only a file that keeps
changing fails the capture. The private copy still has to match its entire
journal. With an exact, nonempty lease, the canonical recheck uses the leased
paths. It can tolerate edits to other paths, even inside a declared directory.
Without that lease, the capture rechecks the applicable declared scopes.
A change to a pinned source file or to the Git HEAD refuses the snapshot
(`review_worktree_source_changed`). At the start of the review the destination
must still equal the snapshot at every file the review binds: the task's own
files (with the files under its declared scopes when attribution is incomplete),
or the whole checkout when the review binds the whole checkout, which therefore
stays sensitive to any concurrent writer. On the first eligible claim with an
exact, nonempty lease, the reviewer gets a snapshot even when no writer has
started. This keeps later disjoint edits out of its reads and diffs. A reviewer
already using the live fallback keeps its original binding. If the destination cannot be
observed because it changed while it was read, the runtime observes it again
instead of abandoning the snapshot. Drift of a bound file still invalidates the
review as described under [review of the task's own changes](#review-of-the-tasks-own-changes).
Without a snapshot (a project that is not a Git repository, a revision whose
snapshot was already abandoned, sprint planning or a private handoff review) the
review waits as before, and a queued review keeps priority over new writers on
its files, so waiting writers cannot starve it. The reconciler removes a snapshot
once its review no longer runs and the copy is still byte-for-byte what was
captured; a copy it cannot prove untouched is retained.

## Reviewer verification reuse

The gateway's `command_run` can reuse a runtime-produced verification receipt
only for the task's current, running review attempt and a byte-identical
`plan.verification` argv on the same project revision digest. Completed checks
return their actual exit code (including nonzero), completeness, digest and
bounded output reference; output is paged with `read_large_output`, not copied
into the response. A scoped metadata alias points to the same immutable output
body. The receipt's `runtime_verification` records the original runtime command
and output identities; accepted `result_submit` check evidence retains
`evidence_source=runtime_verification` and `runtime_command_ref`.

An in-flight check is polled outside the write transaction for at most five
seconds, or the shorter requested timeout. Runtime shutdown or revoked channel
authority ends the wait without launching another command. Shutdown commits a
runtime-only cancellation marker for owned tasks before engine/broker teardown,
so a gateway in a separate MCP process observes it too. If storage cannot retain
that marker, shutdown still tears down the owned engine and MCP server; no
successful wait cancellation receipt is inferred from the missing marker.
Different argv/digest,
a discarded or stale run, missing/incomplete/truncated output, launch failure or
wait expiry uses normal command execution and its existing sandbox policy.
Implementation workers are unaffected. Reuse validates exact runtime start/finish
events and the retained output body; a model assertion cannot supply provenance.
Two aliases of one runtime command cannot verify two checks of one result.
Failure-closure ordering uses the original runtime execution start, not the later
alias request, so returning an old receipt cannot masquerade as a new rerun.

This is observation reuse, not final acceptance. Independent diff analysis, review approval, worker teardown,
mandatory verification and synthesis gates are unchanged. No storage-format or
permission change is introduced. Implemented in `crates/cortex-core/src/lifecycle` and the `workspace-service` native host.

## Plan submission and coordinator polling

When an owner answers a coordinator question, the service records the answer and the need to resume planning in one transaction. The service checks pending resumptions again after a restart. A question with several required answers becomes eligible once all of its answers are recorded.

A coordinator turn that only reads, repeats a refused submission or goes silent is ended by the runtime's per-turn bounds and counts toward the three-turn no-progress limit; see [what bounds every wait](../failures-and-cancellation/index.md#what-bounds-every-wait).

Plan task `scope` is a write reservation used to schedule overlapping writers,
not a read-access list. Reading needs no scope; writing tasks must not list
read-only dependencies there. Read-only/investigation roles retain the required
non-empty context scope, but it neither reserves writes nor serializes writers.
The existing access policy, not scope wording, decides mutation authority.
Reservations use one lexical canonical form: leading/interior `./`, repeated
separators and trailing slashes collapse; `.` still denotes the project root
and glob syntax is preserved. Plan admission, scope requests, access grants and
comparisons of older stored reservations share that identity. This does not
resolve symlinks or add a filesystem security boundary.

`plan.outcomes` (1–32 items) names every required result of the original goal and
the owner's later messages; each task lists the outcomes it delivers (`delivers`), an
outcome no task delivers carries `deferred` with its reason, and a replan or steering
amendment keeps every outcome with the same id and statement (or names it by id alone,
and the runtime fills the recorded statement; the capsule and `task_get_context` list
the outcomes in force verbatim in `plan_summary.outcomes`). The review checks the work
against those outcomes and the verbatim goal, and the task completes only when every
outcome is done; see [the original goal decides
completion](../task-lifecycle/index.md#the-original-goal-decides-completion).

The advertised `plan_submit` contract requires `plan.tasks` to contain 1–64 items and
`plan.verification` to contain 1–16 items; empty arrays are rejected. A
verification command is required for every plan, including an investigation-only
or trivial plan, because runtime verification still runs when no project change
is observed. Copy commands exactly from documented project verification. If the
project documents none, provide the smallest literal-argv command that fails
when the requested result is wrong, using project files and standard tools; for
an investigation-only plan, check the investigated files. `plan.verification`
is the one place the project's whole documented suite runs; worker objectives
name only the tests covering each task's change. Shell operators,
pipes, redirection and substitution are not accepted. When Codex renders the
MCP schema as TypeScript, the required count and meaning are repeated in the
array's own description because it may omit JSON Schema item/count constraints
and nested item descriptions. A count-validation correction repeats that field
description, including the no-documentation fallback.

Each task objective is bounded to 1–8000 Unicode code points. The objective
property description repeats this bound for description-only host rendering.
Measure the complete value before submission; concisely rewrite overlong text
without dropping requirements or silently truncating it. Rejection retains no
accepted plan or worker reservation. Codex and Claude receive the same channel
MCP schema; this does not guarantee model compliance.

Plan model-policy preflight failures retain safe portable classification, rather
than becoming uncertain storage errors. Authorization and identical key/payload
replay precede current policy reads; accepted replay does not revalidate changed
routing settings. Unknown-stage failures remain uncertain, never a guessed
rollback. Preserve the original request and key for reconciliation; see
[MCP tool errors](../failures-and-cancellation/index.md#mcp-tool-errors).

Before a new native proposal is accepted, the runtime rechecks the latest
observations for the current coordinator turn, current revision's planning
specialists and inputs referenced by the proposed scopes, context files or
verification arguments. This includes earlier reads of those inputs in the
same checkout. An unrelated directory listing from an earlier turn can change
without invalidating the proposal. Direct or inline batched `project_read`
observations qualify when they came from the coordinator or from an exactly
bound completed read-only execution specialist. Stable file identities avoid
rereading the contents. Older path-bearing records and replaced files can be
rehashed within a bounded budget. A directory observation is bound to the
normalized listing page the reader received: its offset, entry count, the
directory's total and a digest of those entries, with `complete: false` for a
partial page. When the directory's metadata changed but that page and the total
are unchanged (for example a scratch directory where an entry was created and
removed again), the observation stays valid. Changed or unobservable paths refuse the
proposal with `plan_inputs_changed` so the coordinator can read them again.
The refusal lists up to 128 paths within 8 KiB of JSON-encoded path strings.
It always includes the first complete path, even if that path alone exceeds
the byte budget. `total` counts all stale inputs and `more_paths_not_listed`
counts those omitted. The next proposal rechecks all inputs. The listed
paths come with ready `read_batch` arguments (up to eight reads per call).
A listed stale directory also appears in `directories` with its
reason: `directory_listing_changed` (entries added, removed or renamed),
`directory_listing_unbound` (a read recorded before listing binding),
`not_a_directory` or `directory_unobservable`. The runtime retains the owed paths with the task, so a
replacement coordinator's capsule carries `plan_inputs_owed`: the paths not yet
read again since the refusal, the ones that were, and the same read arguments.
The record is cleared when a proposal passes the freshness check.

`plan_submit` submits only the plan and may include the optional top-level
`next_phase` (`review` or `verification`). This preauthorizes one immediately
matching next phase, subject to the same runtime readiness validation as an
explicit request. The authorization is invalidated if the plan changes or the
phase fails. An unchanged duplicate proposal does not create a revision; the
reply supplies `recommended_call` for the next action. To request a phase
directly, the coordinator calls `start_review` or `start_verification` with
only `request_key`; the runtime validates that the shown pending phase is
still current and ready. After accepting a plan, `plan_submit` asks the
coordinator to end the turn.
While the turn drains, the runtime checks the accepted revision and the
submitting channel. If it can retire that channel safely, it records the
execution baseline and starts eligible workers. Otherwise it records the
reason for waiting once per channel, attempt, revision and reason.
For early dispatch, a retired worker's unresolved command must have a proven
process exit, a matching receipt from a prior revision and a recorded
uncertainty before the current plan was accepted. This permits independent
work to start without replaying the old command.
When `task_get_context` shows no coordinator action is needed, it gives the same
turn-ending hint. An identical repeat read on that channel returns a compact
unchanged-state receipt instead of resending the plan and nodes. The hint is
advisory. The runtime allows the coordinator to finish its turn.
While a decision on review or verification is outstanding, each continuation
includes the current readiness event. Previously delivered reports stay
acknowledged. Only a decision on the authenticated coordinator channel can
authorize the pending phase.

The store (`crates/cortex-core`) holds task state, original goal, plan revision, dependency
nodes, structured results, events and request receipts in the project's [private home SQLite store](../../project/storage.md#where-the-database-lives-and-how-it-moves).
State changes and their events commit together. A plan is validated for exact fields,
known roles, unique node names, existing dependencies, cycles, bounded scope and
verification commands. The coordinator decides whether the proposed work and its
checks address the owner's goal. Verification commands run as literal argv without a shell, so plan submission rejects command substitution, backticks, redirection, pipes, shell operators and standalone parentheses; use a documented project command or script instead. Each new plan node requires a `model` recommendation (`auto`, engine id, or `engine/model`) and may include `model_reason`; neither field grants dispatch authority. JSON `null` for an optional node field (`model_reason`, `complexity`, `work_kind`) is treated as omitted; a required field sent as `null` is still refused. An `invalid_arguments` refusal for a field sent at the wrong level (for example `verification` inside a task or beside `plan`) names the advertised location, such as `arguments.plan.verification`, instead of only telling the model to omit it. The runtime computes tier and effort and revalidates policy and availability. See [automatic routing](../routing-and-fallback/index.md#automatic-worker-routing-tiers-model-hints-and-ranking).

The native host drives planning, execution, independent review,
verification and synthesis. Only dependency-ready nodes are reserved for execution.
Reservations commit before provisioning. The scheduler claims dependency-ready
nodes within any configured per-task ceiling (none by default), all in one pass:
ready writers with disjoint scopes run at the same time, and only overlapping write
scopes, a real dependency or a held owner lease make a node wait.

The coordinator chooses dependency order even when steps use disjoint scopes.
The runtime accepts a valid chain on the first submission. Among ready execution
nodes, a lower `priority` (0 through 1,000,000) runs first. Nodes with no priority
follow those with an explicit one. Ties keep the critical-path order, and queued
reviews retain precedence. Ready workers queue for memory
headroom and the selected connection's available capacity. See
[worker scheduling](../task-lifecycle/index.md#worker-scheduling) for the host
setting and ranking from retained duration measurements. A connection's
validated `max_concurrent_sessions` setting ranges from 1 through 64.
Coordinator reservations do not consume worker slots. A claimed worker whose
engine connection has no free slot waits locally. The task view shows the warning
`waiting_for_engine_capacity` with the reason "Waiting for an engine connection
slot" (`NATIVE_WORKER_CAPACITY_WAITING`, closed by
`NATIVE_WORKER_CAPACITY_WAIT_ENDED`). The worker wakes when a slot's release is
confirmed (and on a one-second recheck) and is admitted in the scheduler's claim
order for that connection. The authority check, slot check and reservation are
one store transaction, so two contenders can never take the same slot. This wait
has no timeout of its own; it lasts while the task's authority stands. An owner
pause, stop, cancellation or service shutdown ends it without launching
anything. Siblings and workers on other connections keep running, and an
ambiguous holder never counts as released. The top-level Start limit (32 tracked
jobs) is a separate admission rule: it still refuses with
`native_capacity_unavailable` and is not queued. A finished worker continues to occupy its
session slot until its engine is confirmed gone and its reservation is released
or safely reclaimed. Scope overlap serializes writing nodes across every task of
the project, including tasks of other chats; review-stage nodes and READ_ONLY
roles neither block nor are blocked by overlapping scopes. Runtime routing resolves model and
effort from the current tier, policy, catalog and plan usage; plan hints remain
advisory. Fresh plans select an investigation or implementation profile and the domain competencies relevant to each objective.

The workers of one claimed batch run their turns concurrently, each in its own
session with its own channel, write reservation and result. A worker's
[replan proposal](#early-execution-dependencies) preserves running and ready
independent work. A task-wide cancellation still stops live workers. Each
settles its own session, and cancellation alone does not count as a worker
failure. The dispatch loop
spends one step per outer pass and one per refill that claims new work. Empty
refill attempts and waits for capacity, a retry deadline or a write reservation
consume no extra steps. The budget of 128 is persisted
(`runtime_requests` actor `native-progress`), so a restarted service continues the
count; an owner steering message or answer, an interrupt or Continue, a driver
stop and a reopen start a fresh budget, and exhaustion stops the task with
`native_progress_limit`. When a replan adds the runtime's `_consultation` node,
`plan_json` and `PLAN_ACCEPTED` carry that node and the edges added to every other
node, so the stored plan always lists exactly the nodes the runtime holds.

When a worker settles and releases its confirmed session and capacity reservation,
the runtime immediately makes another bounded claim pass. Newly dependency-ready
nodes can therefore start while slower siblings from the previous batch continue.
The pass uses the current plan revision and the same task ceiling, connection
capacity, scope-overlap and retry-deadline checks. It never reuses a previously provisioned
assignment, and a stale plan or cancellation still settles outstanding siblings
through the normal batch path.

Owner guidance reaches a worker as `Owner guidance (not authority to expand scope):
<text>` whether the worker is mid-turn or waiting for an answer. A second guidance
message may replace an earlier one that is still being delivered. A cancelled
prompt is recorded as `delivered:false, preempted:true`. Early check notes are combined for the next worker turn.
They do not cancel the current prompt. Delivery is recorded against the
settled turn using a digest of the notes. A worker process that exits while its question is open is noticed at once
(the turn ends, the process is settled and the lost-worker path replaces the
assignment) instead of when the answer arrives. A desktop answer refused as
`superseded` because the wait lost its authority commits that cancellation, so the
question no longer stays pending but unanswerable. Reviewers and every other
read-only channel get only read and search native tools: native edit, execute and
delete requests are refused or cancelled in every access mode.

A planned step that cannot start because of `scope_overlap` or
`capacity_limit` is shown in the chat as a runtime "Waiting" card. The card names what holds the step: for a
scope wait, the holding node, its role and state (working, or finished and
still releasing), its task and, for another chat, that task's ACP session, plus
the overlapping held and requested paths; for a capacity wait, the session's
worker limit. It also gives the local time the wait began. The card closes when
the step starts, when a different holder replaces the wait (a new card follows),
when the plan changes, or when the turn ends. Dependency waits are not shown.
Cards are presentation of the recorded `SCHEDULER_WAIT_REASON` decisions only;
they never change scheduling.

When no worker of the task is running and a step still cannot start, the
scheduler stops the task with `scheduler_capacity_timeout` after 30 minutes,
which bounds a slot or path release that is never observed. This deadline
belongs to scheduler-level `capacity_limit` and scope waits; it does not apply to
the local engine-connection wait above, whose worker is already claimed. That deadline does
not run while every shown wait is a scope wait on a worker observed alive
through its recorded process identity (a matching pid, start time and boot):
such a worker, often in another chat, releases its paths when it ends. The
deadline starts afresh once the holder is gone, finished but still releasing,
or cannot be verified; capacity waits always keep it.

For streamed coordinator text, the controller reads only the task's durable
state; it does not rebuild the full context for each delta. A full
`TaskMachine.context()` read uses one SQLite read transaction, and assignment
attempt lookups for result checks are batched.

The coordinator includes the context for each decision in the question itself,
with the consequences beside the choices. That text commits with
`user_question_request` and is available when the owner opens the form, including
after a restart. Cortex Workspace can still record separate
planning prose received after the question. The usual coordinator-chat language
check applies. A standalone acknowledgement that only says the coordinator asked
how to continue is omitted when it follows a question published in the same turn.
Messages with separate progress or evidence stay visible. The question receipt
tells the coordinator to end the turn without a separate announcement.

While workers run, an unchanged database change fingerprint skips the expensive
scheduler pass. Worker completion and runtime notifications can wake it sooner;
a periodic full reconciliation still runs at least every 2 seconds. Permission
card relay keeps its 0.1-second cadence. The database remains authoritative.
`claim_ready()` first checks for candidates with a read-only query, then takes
a write transaction only when candidates exist and rechecks them there. Ready
nodes are ordered by longest remaining dependency chain, with original row
order as the tie-breaker. Retry-history reads are batched per claim. A change
missed by the fingerprint can therefore wait up to the 2-second reconciliation
interval.

### Tool calls that succeed first and recover silently

A coordinator tool call should be accepted on its first attempt, and a refused call is corrected without telling the owner.

- **First attempt.** `plan_submit` advertises a complete, schema-valid example whose outcome is covered by a task's `delivers`. Its description and the `delivers` property say that every id in `plan.outcomes` needs a task that lists it (or `deferred`), and that every task states `model`, `competencies`, `scope` and `dependencies`. The cause of the most common avoidable refusal, a forgotten `delivers`, is this cross-reference between two parts of the plan, which a field schema cannot express.
- **Specific corrections.** Every refusal the plan tools can return carries its `code`, the `field` it concerns and a hint naming the exact correction (competencies, roles, verification, scope, dependencies, `model_reason`, the live-amendment codes and the routing lock). A full `steer_plan` replacement is told to retain existing routing exactly and to give a new task only `model: "auto"`; a targeted `changes.upsert_tasks` entry carries no routing field. Correctable refusals add `next`: correct the call and send it again now, with no chat message. Enforcement does not change; only the report does.
- **Silent recovery.** The coordinator skill and every coordinator prompt tell the model not to write chat text after an error. The runtime also keeps such text out of the owner's feed: coordinator chat prose written after a failed tool call and before the next tool call is held, and the next call drops it (for example "Removing work_kind and retrying" or "Need to add delivers"). A turn that ends without another call, or prose longer than a short retry note, is shown unchanged, so a real explanation is never lost. Worker streams are not filtered.

### Coordinator prompt context

Coordinator prompts compact nodes superseded by earlier review cycles. The
current implementation batch and its latest reviewer remain full; each older
node keeps its `node_id`, role, status, report reference and verdict.
Historical `not_run`, `unverified` and open `failed` checks remain in
`historical_check_gaps`. Only the prompt's `nodes` projection changes:
all other context fields stay intact, and `task_get_context` continues to
return the full persisted state.

### Worker brief assembly

Execution briefs aim for 12,000 characters. When the serialized coordinator context exceeds 6,000 UTF-8 bytes, the brief points to the complete JSON through `read_source`. The same mechanism applies to an objective or competency rationale exceeding 4,000 bytes in plain or JSON form. Only the active assignment can read its sources. Each reference includes the byte count and SHA-256 digest. Follow `next_offset` until it is null to retrieve the full value.

On first access the service reads the source from the current plan or node in the project store. It checks the digest and publication rules, then writes an anonymous file in the private project state directory. Further reads on the same authenticated channel seek directly to the requested byte range (up to 2,048 bytes). A changed publication policy forces a fresh check. Closing the channel drops its files.

The original task goal and review git evidence use whatever room remains. A shortened field is marked with `truncated: true`, original character and UTF-8 byte counts, shown character count, and a source reference. Workers can read the full task goal from the `constraints` section of `read_capsule`. Review evidence points to `project_git` with its exact `status` or `diff` kind and, when captured already, to the exact `read_large_output` id. Brief previews are informational; the worker can inspect the full source through these existing worker tools.

The runtime inserts an independent code reviewer after execution whenever the
planned work changed the project. When a plan revision starts executing, the runtime
records an `EXECUTION_BASELINE` observation of the project (the same read-only tree
digest and HEAD used for review and verification binding). When every node has
completed, review is skipped only if the project observed now equals the first
baseline since the task was created or last reopened, or a state an independent
reviewer approved. The runtime then records `REVIEW_NOT_REQUIRED` with the reason
and digest, projects it into the pipeline's "Independent review" section, and goes
straight to verification, which binds to that digest. Any other observation, an
unavailable observation, or a revision that already has a reviewer (a fix cycle)
schedules review. The controller makes this decision as soon as every execution
node has an accepted completed result; it does not wait for result-bearing worker
engine turns to finish. Result acceptance revokes the exact attempt's worker MCP
channels transactionally with the node result. New authenticated wire calls,
including result replays, are then refused as `channel_revoked`; the durable
result receipt remains available to runtime recovery without republishing.
Lingering engines still consume
capacity until their exit is confirmed, so a full session or connection can
queue the reviewer. Review independence is checked against the recorded routes. The reviewer's route
is chosen to run on a different model than the execution nodes of the same plan
revision, and preferably on a different engine, whenever the usable routes offer
one. When no other model is available, or an owner pin or request fixes the model,
the review proceeds and carries an explicit warning: the route decision records
`independence.status = "warning"`, the review result carries `review_independence`
with the same status, the runtime records a `REVIEW_INDEPENDENCE_WARNING` event, and
the task facts show a warning for that review. A reviewer recorded on the same model
without that warning is refused as `review_not_independent`; a review whose routes
were not recorded (for example a task in flight across an upgrade) is stored with
`review_independence.status = "unverified"` and shown with the same warning event and
task-facts warning, never as a silent field. Such a warning is shown on the result card; it does not by itself make the result
unacceptable (the accept gate still needs approval, current verification and an unchanged
project folder). In the Workspace owner gate for a native task, once the runtime's own
verification of the current revision passed on the unchanged folder, a worker's or
reviewer's self-reported `unverified` or `not_run` check is a visible note on the result,
not an open check: it needs no acknowledgement and does not block Accept. Self-reported
`failed` checks, policy-blocked checks, failed or missing runtime verification and a
missing approval still block (`crates/workspace-service/src/machine/task_facts_work.rs`). A withdrawn probe that completion accepted is omitted again when its withdrawal is re-derived from the run's recorded output (kept under the channel that ran it, its stored file still hashing to the recorded digest), and a check that still blocks is named in the reason.
For a command assigned to final verification, the result and automatic sprint use the same test for a current matching receipt. An optional live qualification remains visible as a limitation. A required live qualification keeps its evidence requirement, even when it has no command.
A project-folder sprint task's "unchanged" is judged on the files it recorded writing,
because the later tasks of its sprint write the same folder. Independently of routes, a reviewer attempt
that is also an execution attempt of the task is refused as `review_not_independent`.
Review remains independent and digest-bound; MCP revocation
does not intercept native filesystem edits; a writing turn's edits are attributed to the task and invalidate the review
binding. A late engine failure, timeout or cancellation does not replace an
accepted result or authorize a retry of that completed node. Verification and
final completion gates are unchanged, including confirmed absence of live worker
sessions at completion.

Retried nodes and fix nodes are covered because the decision
compares the whole project, not individual worker claims. No model argument or
hint can waive review; `EXECUTING → VERIFYING` is refused without the runtime's own
record. A review result binds to the digest recorded in `REVIEW_STARTED`: the
task's own files' states (with the files under its declared scopes when
attribution is incomplete), or the whole checkout when no narrower set exists
([review of the task's own changes](#review-of-the-tasks-own-changes)).
If what the review binds changed while it ran, for example because another writer
edited one of the task's files, `result_submit` refuses the verdict with
`review_project_revision_changed` before publishing anything. It then records a new
`REVIEW_STARTED` for the current digest (`rebound_from`, `rebind`,
`refused_request_key`). The reviewer re-checks the changes and submits with a new
request_key. The refused request_key never records a verdict
(`review_resubmit_required`). After `MAX_REVIEW_REBINDS` (3) re-bindings, a further
change is refused as `review_project_revision_unstable` and recorded as
`REVIEW_REVISION_UNSTABLE` with the observed digest; nothing is re-bound while the
project keeps changing between submissions. A submission that finds the same digest
as the previous unstable refusal (nothing changed in between) re-binds the review to
that state (`REVIEW_STARTED` with `after_unstable: true`) and is refused
`review_project_revision_changed`, so the reviewer re-reads what changed and the
next submission on that state is accepted. A key refused as unstable never records
a verdict either. Earlier, nothing was recorded past the budget, so every later
submission was compared with the stale binding and the review could never clear.
Final verification and completion certify exactly the reviewed binding. With a
task-file binding they certify the task's own files, not the rest of the checkout,
which no review saw; the plan's commands still run against the real checkout. Each of these reaches the
reviewer as a correctable `isError` result naming the code, `field` `request_key`
and a hint to re-check the change and resubmit with a fresh key. Before this, the binding
was never refreshed, so one change refused every later submission of that review.
The refusal names the other Cortex task when one of that project's writing workers
made the change.

A change by another actor outside the task's own files is charged to the runtime,
never to the reviewer. It can refuse a review only when the review binds the whole
checkout (attribution was incomplete). When no writer of this task changed a file
since the review first bound its revision, the re-binding and unstable records carry
`drift: "external"`, and `review::checkout_drift_tx` returns the evidence for the
reviewer's assignment. A review that then fails is classified `external_outage`
(`rule: checkout_drift`) with a time-only wait (`probe: timer`, host
`project-checkout`): the runtime waits with the usual backoff, without model calls,
and reviews again, without a rung of the strategy ladder and without a review cycle.
A task-file binding re-binds only when one of the task's own files changed, which the
reviewer must re-read, so it never counts as external.

Once external drift has exhausted the rebind budget (an unstable refusal with
`drift: "external"`, or an approved whole-checkout binding invalidated before
verification, since the task was last reopened), the next review is not bound to
the live checkout again. It is admitted in the private read-only snapshot even when
no other task's writer runs at that moment. While another task's writer runs in
the same checkout and no snapshot can be taken, the review waits for a quiet
checkout (`NATIVE_WRITE_CONFLICT_WAITING` with `reason:
"external_drift_quiet_checkout"`). The drift guard and the instability handoff stay
as described above.

Completion compares the retained verification fingerprint and a fresh observation
against the binding that authorized verification. Another task or an independent
process can change that observation without a write recorded for this task.
`completion_project_revision_changed` retains the failed comparison, binding
scope, available expected and observed fingerprints, and references to the
binding and verification records. When retained file states can be compared,
the record includes a bounded list of changed project-relative paths; an
aggregate checkout digest alone cannot identify paths or the writer. If a check's
sealed source no longer matches the checkout, the record identifies that check
and the sealed-source comparison, even if the task-file binding still matches.

The existing stop policy still applies. The coordinator's recovery context
carries the comparison so it can refresh the affected review or checks when
their inputs are known, without treating stale evidence as valid or claiming
that unrelated work caused the drift.

A review that requests changes without structured findings, on a plan with more than
one implementing task, goes back to the coordinator (`RETURNED_TO_COORDINATOR`,
`review_changes_without_findings`) instead of a blind fix of every task; the planning
prompt tells it to read the review report and plan fixes by the roles that own the
affected files. Blind fixes once sent application code to a devops task.
APPROVE proceeds
to verification when its `goal_coverage` reports every plan outcome delivered; an
approval of a stage that leaves an outcome undelivered returns the task to its
coordinator (`REVIEW_GOAL_NOT_MET`, `goal_not_met`) without any verification.
If another review finds the same set of outcome IDs missing, accepting a new
plan alone does not reset recovery. Unless independent review confirms a
newly delivered deferred outcome eligible for its one additional handoff,
the coordinator must choose an unused strategy. The runtime excludes ordinary
repair on the same route and strategies already tried for this stop since
the last relevant owner input. When those choices run out, the coordinator
can propose one distinct approach grounded in the evidence or ask a concrete
question about missing input, authority or scope. Review remains mandatory.

On REQUEST_CHANGES, the coordinator receives the review report and eligible
repair assignments. It can explicitly authorize a displayed scoped repair with
`runtime_recovery_decide` (`targeted_repair`) or choose a repair through a new
plan. The runtime validates that choice against the review, revision, files and
current scopes before creating fix nodes and a fresh reviewer, whose review is
scoped ([scoped re-review after a repair cycle](#scoped-re-review-after-a-repair-cycle));
BLOCK, which names the confirmed problems as findings, stops acceptance and goes
back to the coordinator to address them. INCOMPLETE, which names in `not_covered`
each part of the change the review cannot cover itself, with its dead-end
`blocker` (`missing_access`, `owner_decision`, `other_role_work`,
`tool_unavailable`) and why, is neither an approval nor a block. The reviewer
finishes its own review first: `result_submit` refuses, before publication and
with the exact items in `missing`, an INCOMPLETE part without a valid blocker
(`review_coverage_unfinished`), a required changed regular file (the task's own change) it has not read completely
in its current bytes (`review_file_coverage_required`; a line longer than one
`project_read` segment counts once its segments were followed with `next_column`
to its end, and a file's `review_lines` ranges end at its last line as
`project_read` counts lines, so a final line break adds no unreadable line), a required predecessor report
(its packet's `predecessor_reports`) without a linked chain of direct reads
from the beginning of its exact immutable edition through the last page
(`review_predecessor_reports_required`) and a BLOCK without
findings (`review_block_findings_required`); the review stays the one running
assignment and the same session continues. A later review round reads only what
changed since an earlier one: a listed file that an earlier completed review of
the same task read completely (or through all of its own packet's `review_lines`)
at exactly the current `current_sha256` counts as read, and the packet marks it
`reviewed_before: true` with `reviewed_before_guidance`; any change produces new
bytes that need a fresh read. The earlier read also counts when its review assignment
was lost and replaced by the runtime (an `ASSIGNMENT_RETRIED` of a review node names
the replaced assignment as `previous_assignment`; reads of replaced execution
assignments never count). The one exception is a file named in the `files` of the
previous review's findings: the packet marks it `previous_finding: true`, it is not
`reviewed_before` and it must be read again even at unchanged bytes. A review still
happens in every round; only reads of identical bytes are retained. The file-coverage refusal is a chance to
read, never a loop: after two `review_file_coverage_required` refusals of the same
review assignment the next result is recorded, but an approval that still leaves
required files unread is never recorded as an approval: the runtime records it as
INCOMPLETE (`review_partial_coverage: true`, the reviewer's own verdict kept as
`reviewer_verdict`, a `REVIEW_PARTIAL_COVERAGE` event) with a `not_covered` item
naming the unread files, under the `tool_unavailable` blocker, so the task does not
advance to verification. The `unverified` runtime check `Changed files the reviewer
did not read` still discloses them. Each such `not_covered` item carries
`required_files`, the number of required files it leaves uncovered. The runtime
then schedules follow-up reviews without asking the owner. Each reviewer uses the current packet and
pages through `read_capsule` coverage to find the remaining reads. Earlier
gap lists describe the previous review, even when an older saved objective
included those lists. The runtime refreshes that objective for the active
slice and leaves the original report intact.

When `result_submit` finds missing file coverage, the runtime checks the
authenticated review binding before returning `review_file_coverage_required`.
If the bound revision has changed, it refreshes the packet and asks the
reviewer to reassess the changed inputs. For an unchanged revision the
coverage refusal still applies. A `check_only` preview reports coverage
against the existing packet and leaves revision comparison to submission.

Each slice is a `REVIEW_RERUN` with `coverage_chunk: true`, `required_gap` and
`slice`, routed like the earlier follow-up review (the lineage's earlier refusals do
not excuse its files). Slices continue while each leaves fewer required files
uncovered, up to the number of 200-file packets the first gap needs plus two and at
most 16 per revision; they record `REVIEW_CYCLE_RESET` (`reason: coverage_chunk`)
so they never use the revision's review-cycle budget. Completion still requires every
required file reviewed. A gap of several packets is covered by up to three
parallel slices at once, each a separate independent reviewer (`REVIEW_RERUN` with
`slice_group`, `group_index`, `group_size`). Each slice's packet lists only its own
share of the required files no earlier completed review read, fixed by a stable hash
of the path, so the shares are disjoint whichever slice finishes first
(`changed_files.parallel_slice`). The group settles only when every slice finished
(`REVIEW_SLICES_MERGED`): it approves only when every slice approved its share; a
change request or block of any slice wins and carries the findings of every slice;
files a slice left uncovered, or the share of a slice that failed, add up to the next
gap. A merged result other than a plain approval is recorded on the representative
slice with `merged_slices`. A slice that covers nothing new ends the slices: the gap
stays a `tool_unavailable` dead end (`REVIEW_DEAD_END_ROUTED`) and takes the
technical continuation ladder, never an owner decision. The same holds for
required changed files beyond the packet's individual list (200 files) once the
task's own files are known; the follow-up packet lists the files no earlier
completed review read first, so a large change is reviewed in slices (owner store
2026-12-11: 506 required files beyond the list met one follow-up and the owner was
asked whether to continue in parts). A count of
unattributed changes beyond the list stays a disclosed limit only (owner store
2026-11-21: one review was refused five times for 32 small generated SVG files and
the task waited on the owner). A coverage refusal includes current pages of missing
changed files in `inline_reads`, continuing after the lines this channel already
read. Each refusal delivers up to about 64 KB within the reviewer's read scope
and excludes protected paths. The runtime records the delivered coverage on the
reviewer's channel as it would for `project_read`. If a delivered file page is
incomplete, `inline_reads.next_reads` lists up to eight exact `project_read`
arguments with a path, offset and column. Read those continuations on the same
channel and check the remaining coverage before resubmitting. A
`review_predecessor_reports_required` refusal delivers required report pages
using `REPORT_PAGE_READ` receipts. Continue unfinished report pages with
direct `read_report` calls. For project files, only inline batch results
can add coverage. A deferred result leaves the read outstanding.

The refusal count belongs to the review lineage and the file's exact bytes. Refusals since the
task was last reopened count across reassignments, later review cycles and plan
revisions. Each refusal is matched to the path and `current_sha256` in the
packet active when it occurred. A later packet can therefore give the reviewer
up to two more refusals to read changed bytes, with a cap of four refusals per
assignment. Earlier refusals for unchanged bytes retain their count. When
required coverage is still missing after the budget runs out, the runtime
records a proposed approval as `INCOMPLETE` and routes the gap to a follow-up
review. The follow-up reviewer checks each outstanding item in the current
packet and can group up to eight independent `project_read` calls in a
`read_batch`. An accepted INCOMPLETE
never leads to verification by itself. Any findings start their fixes first, a
`cross_cutting` one included (it is routed as described under
[targeted review fixes](#targeted-review-fixes);
before, an INCOMPLETE review with a cross-cutting finding skipped its fixes, went to
verification and lost the finding). Otherwise `REVIEW_DEAD_END_ROUTED` records the
blocked parts. For missing access or unavailable tools, the coordinator receives
the exact gaps and reasons, the report reference and the observed reviewer
route, including the recorded gateway tool catalogue and access mode when
available. An advertised tool does not prove access to a particular target.
The coordinator chooses how to obtain the missing observation and verify the
required permission before a new independent review. This gap alone establishes
no defect and schedules no repair or repeat review. Only runtime coverage
pagination can continue automatically while the unread count decreases.
Only the owner's decision makes such parts disclosed unverified limits
(`REVIEW_LIMIT_DISCLOSED` with `owner_authorized: true`, the review result marked
`review_limit_owner_authorized`): an `owner_decision` part the owner
already decided, in this plan revision or an earlier one since the newest reopen or
owner message: its reason cites an owner question that was answered, or an earlier
review routed the same item as an `owner_decision` dead end and an owner answer
followed. The same item is recognised after rewording: the same item name without
the reviewer's detail, or only file names the decided items already named (one item
for three generated files split into one item per file). It becomes a disclosed
limit (`Review did not read …`, with `LOOP_BROKEN` naming the earlier answer), not
another question (owner store 2026-11-21: ten identical questions after the owner
chose to close as is, the last ones after the decided item had been split per file); or
any review dead end after the owner answered a loop question an earlier version
left open with `accept_unverified`. Only such a review binds verification and completion like an
approval; one the runtime disclosed without the owner (a store from an earlier build)
does not. Otherwise the task continues with `review_incomplete`
through coordinator recovery in every run mode ([no-stop
policy](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder)). A decided
owner item is skipped when that stop is classified, so it never becomes an `ask_owner`
continuation either.

An incomplete review that failed on its own local diagnostic can get one fresh
assignment in the same revision. The runtime requires a complete failed
observation from that assignment on the unchanged submission binding. The retry
uses the current review packet and asks for a different way to obtain the missing
evidence. The failed observation remains in history. A confirmed implementation
finding, blocked required file, external access problem, owner decision, or
changed review binding follows its existing route.

A private recording and transcript handoff can register their exact paths for
word-for-word comparison. The review packet offers the check after the runtime
observes both files in a complete checkout snapshot. If the check is unavailable,
Workspace asks whether to keep it required or continue the private handoff without
it. The selected exclusion applies to that check, those files and that snapshot.
Supplemental review keeps other outstanding items and the result discloses the
comparison as not run. Existing coverage, verification and publication controls
still apply.

A fix and review round
continues only on progress: when a REQUEST_CHANGES review finds the reviewed bytes
unchanged after the assigned repairs for the previous review completed, or the same findings (files and
fix, with case and spacing normalized) as the previous review of the task, also when
that review belongs to an earlier plan revision, the runtime records
`REVIEW_NO_PROGRESS` (`previous_revision`, `across_revisions`, the findings `key`)
and `LOOP_OBSERVED` (`kind: review_findings`, with how many reviews of the task
returned those findings) and stops once with `review_no_progress`, a continuation
that changes approach, instead of another round. A supplemental review held to
complete coverage can find work to repair on the same bytes. The review-cycle budget belongs to
the reviewed work across plans. A fresh budget is available when an independent
approval and runtime verification precede a recorded owner decision that returns
the task to planning. The next execution must begin at the verified checkout.
It must then have a fresh independent review with a finding on a required change
outside the verified stage's declared work. Findings from the earlier work
retain their budget. Ordinary replans and checkout drift preserve the budget.
The `review_cycle` still numbers the reviews and fixes of one revision. Low-risk work has a two-cycle per-revision limit and a two-round
lineage limit. Standard and high risk allow three cycles per revision. From the
third change-requesting review in their lineage, a further round needs a finding
with previously unseen files and normalized fix. Twelve change-requesting rounds
exhaust that lineage budget. The runtime stops with
`review_cycle_limit` (`LOOP_OBSERVED`, `kind: review_cycle`, with both counts).
At this limit, the coordinator receives the current findings, a bounded history
and prior decisions. It can choose a different plan or explicitly select an
eligible scoped repair from the displayed assignments. The runtime does not
offer standalone evidence collection or an unscoped fallback repair here. For
an authorized local correction, the runtime appends the coordinator's guidance
and records `TARGETED_REVIEW_REPAIR_ASSIGNED` with the revision, review, cycle
and exact repair nodes. Only those repairs keep the current routing without a
cycle-based escalation. After they finish, that record permits the next
independent delta review even at the cycle cap. The lineage count and
per-revision count stay intact. A new review can require a new decision. An
intervening owner instruction, changed binding or uncertain effect sends the
work back to planning.

The per-revision limit is about the same problem coming back, not about the number of
reviews: when the review that would reach it raises a finding no earlier review of the
lineage raised, the runtime records `REVIEW_CYCLE_RESET` (`revision`, `base`: the
counter value at the reset) and the fix round goes ahead. The limit then compares
`review_cycle - base`, while `review_cycle` itself keeps numbering reviews and fixes
so node ids stay unique. Identical findings still stop as `review_no_progress`, and the
lineage budget above bounds the total.
Counting findings instead had stopped a task whose reviews each found one different
problem (owner store 2026-11-22). Before this, each continuation's new plan started a fresh budget, and
one task ran nine review-cycle ladders with eighteen change requests (owner store
2026-11-21). Every reviewer's assignment
carries a `review_packet`: the files the reviewed work changed (path, change kind,
the plan node that wrote it; at most 200, the rest counted by folder), built from
the difference between the execution baseline's per-file manifest and the folder
now plus the writes the sessions recorded, never from Git alone, with
`complete: false` when only recorded writes were available (changed Git-ignored
files are not deliverable: they only add an `ignored_files` note); the predecessor
reports with their size and page count, split into the required reports of this
review's round (`predecessor_reports`) and optional context (`optional_reports`:
earlier rounds, work without recorded writes, earlier plans; see
[roles and delegation](../roles-and-delegation/index.md)); and the review's read scope, checked to
cover every required changed file.

During a repeat review, Core compares the recorded file hashes with the
current files and follows dependencies in the same plan revision. If a
repair changes an input to a previously completed check, the review packet
identifies that check in `previous_review.changed_inputs`. Its report becomes
required even when the check wrote no files. The current reviewer must read
the bound edition and assess whether its conclusions still apply. A read
from an earlier attempt cannot satisfy this obligation. An unavailable
report leaves coverage incomplete. Independent results remain in place.
See [review coverage](../../../crates/cortex-core/src/lifecycle/completion.rs).

The runtime claims the reviewer before
reading the checkout and computing line ranges. That preparation leaves the
project writer available for other tasks. It checks the current assignment,
packet inputs and file identities at publication and rebuilds a stale packet
before dispatch. A change set the host could not enumerate never makes
approval impossible: the required listed files must still be read completely, and an
approval then carries an `unverified` runtime check (`REVIEW_CHANGE_SET_LIMITED`)
that the final result discloses under Not verified, telling the owner to inspect
the folder. A listed file whose current bytes (exactly those of its
`current_sha256`) have no reviewable text is not a missing read either: the packet
marks it `review_content` `binary` (not UTF-8, or containing NUL), `image` (a
recognised raster image, or an SVG: text that opens with `<svg`, an XML prolog or
a comment and names `<svg` within its first 4 KiB), or
`opaque` (encoded or minified text of at least 8 KiB whose lines average over 1,000
bytes, or whose lines are all base64-like), or `bulk` (text whose required bytes, its
`review_lines` ranges or else the whole file, exceed 64 KiB, about eight
`project_read` pages, such as large generated data; the packet then adds
`review_content_guidance`), and a read of such bytes that found no text proves the
same. A `bulk` file the review did not read completely is disclosed as the
`unverified` runtime check `Changed files too large to require a complete read`. Unless the review read it completely (an image through a
direct `project_read`, which shows it), an approval carries the `unverified` runtime
check `Changed files without reviewable text` naming those paths, disclosed the same
way. Every binary read records hash-bound coverage of its bytes, single or in
`read_batch`, and so does a direct image read; a batched image read records nothing,
because the batch refuses image replies (`batch_multimodal_unsupported`) and the
image never reaches the model. A batched text page larger than the batch's inline
item bound (which the batch defers) records nothing and claims only the coverage
recorded before it (`coverage_recorded: false`); before this, the page reported the
coverage it would have added.
Three unsuccessful review cycles on the same problem block further automatic
work. The loop never treats an ordinary final model message as a worker result.

### Reviewer handoff

The reviewer can ask `read_capsule` for current file-coverage status before
submitting a verdict. Follow the returned cursor to page through the listed
paths. Each outstanding entry gives the next step. Where a matching partial
read exists, `resume_project_read` can identify the next page or segment.
The status distinguishes changed files, deletions, directories,
scope limits and historical paths without a file version in the packet. Only
coverage for the whole packet can establish that every listed requirement is
current and read. Read outstanding paths in bounded `project_read` pages. The
status view records no file reads. The runtime rechecks coverage and binding
independently when it receives the verdict.

Reviewers default to publishing their complete Markdown report inline with
`result_submit`. The same immutable publication and shared decision brief apply;
verdicts are APPROVE, REQUEST_CHANGES, BLOCK or INCOMPLETE. Draft publication stays
available for genuine incremental editing and other roles. This is guidance,
not a claim that either engine necessarily follows it.

Before the existing git status/diff, the runtime adds a metadata-only
`runtime_verified_facts` block, capped at 4,096 serialized UTF-8 bytes:
- Current execution nodes' checks backed by verified same-attempt receipts:
  submitted name labels, recorded outcomes, current outcomes and receipt refs.
  Names are labels, not verified interpretations; these receipts are explicitly
  not asserted to bind to the reviewed digest.
- Exact planned verification argv, labelled as planned, not passing evidence.
  The runtime itself runs that exact argv, authoritatively, on the approved
  digest after approval; the reviewer
  should not re-run the same argv solely to duplicate it, and never records it
  as its own deferred or not-run check, since the runtime closes it from its
  own receipt. Matching deferred checks close only through complete passing
  runtime evidence and identical argv with matching author, approved and
  current digests.
- Changed paths and before/after kind, SHA-256 and byte size versus the current
  plan's execution baseline, not HEAD or a claim of worker authorship. Regular
  files use content hashes; symlinks use hashes of link text without following
  targets and have no content size. Directories/special entries have no hash/size.
  Deleted paths have no after metadata.

Execution baselines retain path metadata with the existing revision observation.
Older baselines without it report `baseline_unavailable`; unavailable or drifted
captures report a diagnostic, never an observed empty change set. Tab/newline-containing
regular and directory paths are preserved. Ambiguous unescaped symlink path/target
boundaries or malformed manifest records make the complete metadata comparison
unavailable (`path_metadata_unavailable` for the current capture), not partially
observed. Link targets remain hashed, never disclosed or followed. Facts carry
the review and capture digests; only a matching capture supplies path deltas.
A rebound refusal refreshes the block for the new binding or explicitly reports
refresh unavailable. The block carries no worker summaries, report bodies,
blocker prose, file contents or command output. Existing dependency report
references are unchanged; two-step withholding of worker interpretations is not
implemented.

Oversized entries are omitted whole with `truncated` and per-section omitted
counts. The bounded block is retained under the review assignment's existing
`read_large_output` access, and brief truncation retains that exact reference.
The retained block still reports its omitted entries; it is not a complete
inventory when truncated. This context does not replace independent analysis,
targeted checks or final runtime verification.

Implemented in `crates/cortex-core/src/lifecycle/review.rs` and the `workspace-service` native host.

### Coordinator return budget

A failed worker (`worker_failed`), a worker the owner stopped when nothing else can run (`worker_stopped_by_owner`), a lost worker whose retries are used up, a review that requests changes without findings on a plan with several implementers (`review_changes_without_findings`), or a review finding whose repair file no current task's scope covers on such a plan (`review_findings_unowned`) returns the task to the coordinator instead of stopping. The runtime records `RETURNED_TO_COORDINATOR`, revokes the worker channels, cancels the live assignments and moves through RECOVERING to PLANNING. `MAX_COORDINATOR_RETURNS` bounds these returns. The count covers `RETURNED_TO_COORDINATOR` events after the task's latest `PLAN_ACCEPTED`, `USER_ANSWER_RECEIVED` or `USER_STEERING` event. An accepted plan or explicit user guidance therefore renews the allowance, and failures in earlier plan revisions do not exhaust later work. A second bound, `MAX_AUTONOMOUS_COORDINATOR_RETURNS` (6), counts returns since the user last spoke (`USER_STEERING`, `USER_ANSWER_RECEIVED` or `WORKER_USER_ANSWER_RECEIVED`), across plan revisions. A new plan alone does not renew it, so a coordinator that answers every return with another plan of failing work stops for the user instead of looping. The boundaries are event ids, so existing stores need no migration. A sprint plan review that requests changes returns the plan with reason `plan_review_requested_changes`. Completion of a planning task weighs only the newest plan review; earlier, superseded plan reviews and their checks do not count, and a plan review records no execution-route independence warning.

When either allowance is exhausted, the return is refused. A worker failure or an exhausted lost-worker retry then becomes a continuation on the strategy ladder (no-stop policy): the next attempt escalates its route, consults, or hands the work to another role; the owner is not asked. Review findings without an eligible scoped repair remain with the coordinator for a new plan or decision. The runtime does not assign every branch as a fallback, and findings for files no current task owns are returned with the report and paths when the return is available; if not, the task stops with that blocker.

An owner-stopped worker or reviewer (its node is `cancelled` and a `WORKER_STOPPED_BY_OWNER` event follows the latest return to the coordinator) does not end the task. Cancellations the runtime makes itself when it returns to the coordinator carry no such event, so they never trigger another return. The stopped worker's open question is cancelled with it. Independent siblings keep running. Once no node is running and none is runnable, the runtime returns the task to the coordinator with the reason `worker_stopped_by_owner`, so it can replan or finish. Dependents of the stopped node never start silently: the return cancels them with the other unfinished nodes. When the return allowance is exhausted, the stop question says in plain words that a worker was stopped and the remaining planned work depends on it or has nothing left to run; it never shows an internal code.

An explicit [coordinator stop](../steering-and-questions/index.md#stop-a-worker-to-replan) pauses new claims and returns to ordinary planning after the running siblings and the stopped attempt's managed effects settle. It is not a worker failure or an accepted result, and it uses the same bounded coordinator return.

For a worker failure, the controller first waits for every running or pending independent sibling to finish, so the coordinator or the user sees all results before the decision. Repeated returns without a new boundary stay bounded. Several accepted revisions can still follow one another over a task's lifetime, but only up to the autonomous bound between user inputs.

### Targeted review fixes

A follow-up review packet records which required files changed bytes since the
previous review's confirmed reads. It links the earlier review and report and
records the old and current hashes. Required files with matching read evidence
remain covered. Files with missing or ambiguous evidence follow the normal
coverage rules.

A reviewer that requests changes may cite a failing check as its finding. That
review is recorded as completed and sends the finding to the coordinator for a
repair decision; it needs no `assignment_outcome=failed`, which stays reserved
for a review that itself failed. An APPROVE that cites an open failed check is
still refused, and an explicit `assignment_outcome=failed` still fails the review.

A reviewer may add optional structured `findings` to a REQUEST_CHANGES result:
each names a plan task (`node`), the `files` the fix changes, the `fix` itself
and whether the problem is `cross_cutting`. The field is offered and accepted
only on a review assignment (`reviewer_only_findings` otherwise) and is ignored
with any other verdict. Ordinary implementation findings require files within
the task's current effective scope. The review packet lists the effective repair scopes for the current plan. When a path falls outside the named scope, the refusal identifies a matching node if the scope has a unique owner. Shared paths can belong to several nodes. A reviewer can cite supporting paths in `evidence_files`. Those references stay with the finding and grant no write access. A finding may reference an original plan
task or a recorded fix that maps to its current original branch. A historical
task reference without a current node is usable only when the listed files map
to one unique current scope; otherwise it follows the ordinary conservative
scope fallback. Unknown references are refused, including on retries.

The review packet lists eligible execution nodes and their report IDs in `evidence_finding_targets` for the current plan revision. A reviewer can describe an unfinished goal in the report. When missing work prevents coverage, the reviewer can submit `INCOMPLETE` and name the behaviour, blocker and reason in `not_covered`.

For missing execution evidence, the reviewer can submit a finding with
`type="evidence"`, the producing execution node and `files=[]`. For example,
the reviewer can ask for each message sent in a device test, its complete
reply and the outcome for that case. An optional `report_ref` or `check_id`
must match the named node's recorded result. A check name shared by two
entries requires a unique receipt. The coordinator can include missing
observations in an ordinary plan as a read-only assignment, or combine them
with an authorized code repair. The follow-up report goes to independent
review. Evidence-only collection is not offered as a targeted repair at the
review-cycle limit.

Sprint plan findings name a key from the exact submitted plan, and sprint
revision findings name a member or new key from the exact submitted changes;
these proposal-level findings may have an empty `files` list, while any listed
paths must be safe relative paths. A sprint plan or revision reviewer requesting
changes must submit at least one valid structured finding. If none are submitted,
the runtime refuses the result before publication with
`sprint_review_findings_required` and keeps the review session open for correction.
Unsafe file paths are also refused on retries. The ordinary review packet lists
current and retained references from its own evidence. Follow-up reviewers receive
the previous structured findings with their original node and revision, the
repairs already scheduled, and the current plan nodes that can receive the
finding. The current nodes are resolved again against the new scopes after a
plan revision.

For a coordinator-authorized targeted repair, the runtime maps each finding's
files to current plan nodes whose scopes own them. It creates only the selected
in-scope repairs, gives each its assigned files, finding and review `report_ref`,
and preserves dependencies among the selected branches. A cross-cutting finding
can be split among current owners. The worker reports changed paths, nearby
locations checked, verification and remaining findings; a fresh independent
review follows. Missing or empty findings, evidence-only findings, unknown
references, unowned files and other unassignable findings do not produce a
broad fallback that assigns every branch. The coordinator receives the report
and available repair information and chooses a new plan or other eligible
action. Unowned files are returned with their paths when the coordinator return
is available; otherwise the task stops with the unowned-finding blocker.

**Review repairs.** The coordinator must authorize an offered scoped repair or
choose a repair in a new plan before any fix is scheduled. For an authorized
repair, the runtime creates a General writing assignment for the current
responsible owner and keeps that owner's effective scope and inherited route.
It derives domain competencies from the repair files; the coordinator's
guidance accompanies the assignment. Evidence-only findings require a
read-only assignment during ordinary planning and are not offered as a
targeted repair at the review-cycle limit. A new independent reviewer checks
authorized repairs after they finish.

### Execution failure repair

When a writing execution worker submits a failed assignment with an open,
verified failed check, its first submission receives repair guidance. The same
attempt can fix the code and rerun the exact command within its authorized
scope. If the failure persists, the worker may publish the failed result and
the runtime returns it to the coordinator within the existing recovery limits.
Read-only workers report the failure for a writing assignment.

A published execution failure with a verified open check survives a replan.
Completion requires a later verified pass of the same intent on the current
revision, bound to the reviewed digest: a worker check with the same argv and
working directory (on any profile, `command_run` or `outside_command`), a worker
check passed under the same check name, or, for a project command, a complete
final verification receipt with the same argv and working directory. The
original failure remains in its report. An unresolved prior project check sends the
task back to the coordinator once (`unresolved_prior_worker_check`); after that one
continuation, a prior check that is still neither rerun nor superseded is
disclosed instead of blocking completion. A worker's own diagnostic probe from an
earlier failed revision is disclosed at once, without that continuation (owner store
2026-11-22: returning one cost a whole plan revision): `PRIOR_WORKER_CHECK_DISCLOSED` records
it as an `unverified` runtime limit naming its revision, node and whether it was
the worker's own diagnostic probe (an inline `python -c` or `sh -c` script, a
`git status` or `git diff` scope probe) or a project check. It is never recorded
as passed. The coordinator has no tool to retract a prior probe with a reason.

Worker results bind to a published report owned by the exact provisioned attempt.
The result receipt retains a content digest.

### Qualification is not completion alone

A read/search response and an execution worker's QA label are not automated
check receipts or mandatory-review verdicts. Inspect the complete nested tool
reply: errors may exist only in content blocks when structured data is absent.
Use a real same-attempt command receipt on every passed automated check;
never manufacture a gateway ID. Preflight readiness is not dispatch; dispatch
is not assertions; `COMPLETED` alone does not qualify an API.

The qualification assertion reader preserves valid runtime unchanged-project
waivers. Its `--require-review` option instead requires an actual review node
and the matching attempt's structured `APPROVE`. Use a tiny real edit in a
disposable fixture for that scenario; never force review by changing lifecycle
metadata. Arbitrary prose `REQUEST_CHANGES` is not a runtime verdict, although
a real unresolved assertion or failed check still blocks qualification.
See [public read evidence](../tool-discovery-and-read-batch/index.md#executable-public-evidence).

### Check evidence

`result_submit` `checks` are automated checks: each one is an executed command
with an exit code. Qualitative review remarks, read files and inspected code belong
in the report body, not in `checks`. `project_git` status/diff is context
only, not a check receipt: its retained `large_output_id` is an output identity,
not a `tool_call_ref`. The response does not expose command-receipt
`exit_code`/`complete` fields. To check a Git invariant, run a meaningful
exit-status check such as `git diff --check` through `command_run`.
The advertised `result_submit` schema carries
this contract in its property descriptions; `assess_check`
enforces it.

A worker result must contain `report`, a required top-level plain string: the
exact `report_id` of a report published for that worker attempt, or the complete
inline Markdown, titled by the optional `report_title` or else by its first
heading. When publishing a draft with `write_report`, pass its returned
`report_id` alone as the later `result_submit` `report`. Without a draft, inline
submission publishes the report as part of the result. The report is in the
schema's plain `required` list, not only in a conditional: models fill that list,
and with a root if/then/else alone reviewers sent just summary, checks and
verdict. It is a string rather than an object because Claude engines emit a
top-level string argument verbatim but hand-write JSON for object values: the
former `report: {title, markdown}` object let Sonnet 5 workers break the escaping
of nested Markdown, and the engine refused those calls before Cortex received
them. Any other identifier-shaped `report` (a draft id, a receipt, a malformed
report id) is refused with `invalid_arguments` before anything is published. If the report is missing, the
correction may suggest a report only when exactly one eligible own published
report is available; this hint does not bind the report, and the worker must still
submit an explicit reference or inline report. A report identifier is not a
check receipt.

The advertised check object uses `name` and `outcome` (not `status`), with
`passed`, `failed`, `not_run` or `unverified`. Only `not_run`/`unverified` require a
concrete `blocker`; `passed`/`failed` omit it. A `passed` check requires same-attempt receipt evidence as
described below. Optional argv-form `command` is descriptive, not proof. Malformed
submissions return field-path corrections where available.
For a verified pass, copy `tool_call_ref` from a completed, exit-0
`command_run` or confirmed `outside_command` result of the same attempt.
`closed_by` is supplied by the runtime for a failed check closed by an exact
later passing rerun; workers do not submit it. A missing or weak receipt does
not become a pass merely because its string has the right shape or a worker
also supplies `checks[].command`. That argv is
accepted as descriptive text on a passed or failed check; only the gateway receipt
establishes the run. Neither submission nor completion compares it with the
receipt's argv, so a verified pass whose description differs (an abbreviated
inline script, say) does not hold completion. Results retained by earlier builds
with such text complete the same way, and a result an earlier build held in
recovery for only that reason (`completion_worker_check_unverified`) is checked
again on the next start. Reviewers
must send `verdict` as `APPROVE`, `REQUEST_CHANGES` or `BLOCK` (the lowercase
spellings are normalized); other workers must omit it. Malformed submissions
report the exact argument field path and accepted form where available.

A `passed` check is **verified** only when its `tool_call_ref` names exactly one
gateway receipt that is:

1. a `command_run` or user-confirmed `outside_command` (its `TOOL_AUTHORIZED`
   operation), authorized on a channel of the same task **and** the same attempt;
2. complete: a completed durable receipt with no `failure` (not pending,
   interrupted, timed out, authority-revoked or cancelled) and an integer exit
   code of 0;
3. backed by a complete retained output: the receipt's `large_output_id` names a
   `large_outputs` row of the same task, bound to the same ref and attempt, not
   truncated, with the same exit code and no failure. The receipt itself inlines
   at most 64 KiB of `output`, with `output_truncated` and the full `byte_count`;
   that inline cut never affects verification, and `read_large_output` pages the
   complete retained bytes;
4. recorded with its `argv`, and that command is not a trivial stand-in (below);
5. cited by no earlier check of the same result (one command, one check);
6. bound to the submitted work (`revision_binding`, see
   [check history](#check-history-and-current-outcome)): the whole checkout was
   unchanged from launch to exit and is the submitted one, or the run's work set was
   unchanged from launch to exit and is unchanged at submission. Otherwise
   `evidence_gap: "revision_mismatch"`.

A passed claim whose receipt no longer binds names why in the refusal. When a
retained work-set observation exists but is stale (or its files changed while the
command ran), `open_failed_check` shows that recorded scope and says it is stale or
moved, instead of "no work-set scope was recorded", which is kept only for a receipt
that truly has none. The observation is diagnostic context only and never verifies a
check (`work_set_observation` in `crates/cortex-core/src/lifecycle/worker_checks.rs`).
When `trivial_command` is caused by the program word of an inline `sh`/`bash` check
(a `~` path such as `~/.cargo/bin/cargo`, or another expansion), the refusal names that
word and asks for the absolute path in the same `umask NNN && timeout ... <program>`
form (`unsupported_program_word`); the command still ran and its receipt is kept. The
`command_run` and `outside_command` schemas state the same restriction.
When the cited command is an inline `sh`/`bash` script that chains several checks
(two or more commands besides `umask`/`cd`/`export`/`set`, joined by `&&`, `;`, `|`,
`||` or a newline), one receipt cannot verify any of them: the downgraded check's
blocker and the `check_blocker_required` refusal name the individual checks (program
and first operand only) and show the split, one argv per check each cited on its own
check (`compound_checks`, `compound_checks_diagnostic`). A plan whose
`verification` holds such a script is refused as `verification_compound_command`
with the same correction; the `command_run`, `outside_command` and `result_submit`
schemas carry a split example.

**Trivial-command rule** (`trivial_command` in
`crates/cortex-core/src/lifecycle/completion.rs`). After leading
`NAME=value` assignments and the launchers `env`, `timeout`, `nice`, `nohup`,
`command`, `exec` and `time` are removed, a command is trivial when nothing is
left; when its program basename is a no-op, printer, listing, file read or search
(`pwd`, `ls`, `echo`, `printf`, `cat`, `head`, `tail`, `tee`, `find`,
`true`, `cd`, `env`, `which`, `stat`, `wc`, `sort` and the rest of that
list); when it is a `grep`, `egrep`, `fgrep` or `rg` that is not quiet (no `-q`,
`--quiet` or `--silent`), names no pattern, or asks for help, the version or a file
listing; when it is a `test` with no operand or a `[` without operands and a closing
`]`; when it is a read-only `git` subcommand (`status`, `log`,
`show`, `branch`, `rev-parse`, `ls-files`, `remote`, `config`, `describe`) or
`git diff` without `--check`, `--exit-code` or `--quiet`; or when it is a
`zsh`/`ksh` `-c` script, or an `sh`/`bash`/`dash` `-c` script outside one recognized
form. That form is setup commands followed by exactly one simple command, joined by
`;` or `&&`: setup is any number of `umask NNN` (three or four octal digits),
`export NAME=value...`, `cd DIR` and `set` with only `-e`, `-u`, `-x` or
`-o pipefail`; the last command is then classified like direct argv. The script may
contain only words of unquoted letters, digits and `_./:,+@%=-~*?^`, single-quoted
text, double-quoted text and plain `$NAME`/`${NAME}` expansions. A pipe, `||`, a
single `&`, a redirection, grouping, a subshell, a newline, a comment, a backslash,
a backtick, command or process substitution, `$'...'` and every other `$` form make
the script trivial, as do an empty command (`;;`, a trailing `;`), unbalanced
quotes, and a last command whose program word holds an expansion, glob or tilde
(other than a leading `$HOME/` when the script does not assign `HOME`) or is a
shell keyword or code-running builtin (`if`, `for`, `while`, `coproc`, `eval`,
`source`, `.`, `trap`, `alias`, `umask`, `wait` and the like). The exit status of
such a script is therefore the last command's, or a failing `&&` setup command's,
never a masking one's. So `bash -c "umask 022; cargo test --locked"`,
`sh -c "umask 022 && cd web && npm test"` and
`bash -c 'umask 022; exec timeout 900 "$HOME/.cargo/bin/cargo" test'` verify,
while `pytest || true`, `pytest; echo done`, `pytest | tail -5`,
`cargo test > log 2>&1` and `umask 022` alone are trivial. A file test or a
quiet search is an assertion, not a stand-in: `test -f notes/a.txt`,
`[ -s out ]` and `grep -q alpha notes/a.txt` exit nonzero when the result is
wrong, so a plan whose result is a file's presence or content may verify with
them (2026-11-25: such a plan was refused although no other check existed),
while `grep alpha notes/a.txt` and `rg needle src` stay trivial. Before this, every
inline script was trivial, and the `umask 022` this repository requires pushed
workers' checks into exactly that form. This is a bounded recognizer, not a shell
parser or a shell security boundary; direct argv is always the simpler route,
because the gateway retains the complete output anyway. Anything else (a test
runner, linter, type checker, build or project script) may verify a check. The
rule does not prove that a nontrivial command tests *the named* check (for example
an inline `python3 -c` program); that correspondence is the independent reviewer's
judgement, and the reviewer sees the exact `argv` in the receipt.

Engine-native tool calls (the engine's own shell, read, edit or search tools) are
recorded in `tool_result_observations` for display and audit only. The runtime
never observes their exit code or retains their complete output, so they never
verify a check; run checks through `command_run`.

**Only cited commands are checks.** A command the worker ran is not a check by
itself: only a `checks` item that cites its receipt makes it one (and an earlier
submission's cited failure stays one, below). A diagnostic, observation or
teardown command the worker does not cite never blocks a success result; the
report describes it. A check may state its expected status with the optional
`expected_exit_code` (0 to 255) on its `passed` item. Use 1 to 255 when success is
a nonzero exit (for example `pgrep` exiting 1 because no emulator process is left,
or a search that must find nothing); explicit 0 means the same as omitting the
field. This does not replace the required `checks` array: send `[]` when there
are no checks to report. The runtime verifies the cited receipt against that statement:
the run completed with exactly that exit status and intact output, bound to the
submitted checkout or work set, and no later run of the same command ended with
another status. Completion revalidates the original receipt against the same
accepted status. A different status is the check's failure, kept as `failed` with
`evidence_gap: "unexpected_exit"` (and `later_run_failed` for a later run); a
signal or an incomplete receipt is never a pass. With a stated `expected_exit_code`
of 1, a printing search (`grep`, `rg`, `git grep` without `-q`) asserts that nothing
matched and is not trivial, and such a citation is no longer dropped as a
diagnostic exit. The statement never relabels a test, lint, type check or build
that reported failures. A run killed by a signal (an emulator that crashed while
shutting down after the cited checks passed) has no exit status: cited as
`failed` it is not a verified failure, and the `open_failed_check` item says so
and names the route: cite it as `unverified` with a blocker naming the residual
risk, or leave it uncited and describe it in the report. A receipt that is not a
verified failure counts as cited again when a later submission cites it as
`unverified` or `not_run`. An `unverified` check with its blocker is a disclosed
gap; a refusal that lists it says it does not by itself refuse the result.

**Insufficient evidence is kept, never refused silently and never promoted.** A
`passed` claim that is not verified is recorded as `outcome: "unverified"` with
`claimed_outcome: "passed"`, the structured `evidence_gap` code and a runtime
blocker; it is a disclosed gap that synthesis must list in `not_verified` unless
a later result closes it under the check identity rule below. A `passed`
claim whose cited command exited nonzero is treated as `failed` (an observed
failure is never softened) with `evidence_gap: "nonzero_exit"`. A claimed `failed`
check is always kept as `failed`. A new submission containing an open failure
is refused with `open_failed_check` before anything is recorded or published,
unless the worker explicitly sends `assignment_outcome: "failed"` to submit an
intentional failed assignment. The refusal leaves the channel active and its
request key reusable. Its `missing` items name each open check by its name and
`tool_call_ref`, the gap that keeps it open and what closes it
(`worker_checks::open_items`), naming a program and receipt references, never argv
text or output: `no_passing_rerun` (no later run of the same argv, cwd and
profile), `later_run_unresolved` or `later_run_failed` (the latest rerun has no
complete result, or failed too), `rerun_not_cited` (the latest rerun passed but no
check cites it and it did not observe the exact submitted checkout; a rerun the runtime observed passing on the exact checkout closes the failure itself, recorded `flaky: true`, `closed_as: "runtime_observed_rerun"`, never as a passed check). A passed check citing the exact rerun (same argv, cwd and checkout) closes the failure whatever its name, and a later command run with no recorded identity (killed, no receipt) does not block that closure when a recorded passing rerun observed the exact checkout. A failed run an earlier submission cited and this one omits is carried over by the runtime as a failed check (closed by the exact rerun when one exists) instead of being refused. A failed run whose own recorded output names project files that all were written by other assignments or tasks, none in this assignment's work set, is attributed by the runtime (`attributed_to: "other_work"`, `foreign_failure` with the named paths and writers; `worker_checks::attribute_foreign`): it stays a failed run in the record, is disclosed, and no longer blocks the result or completion, but it is never a pass of this assignment's own check. Evidence the runtime cannot establish (no recorded work set, output not inline and complete, a named file nobody else wrote) attributes nothing. Neither marker can be supplied by a model. The other open-check items: `rerun_named_differently`, `rerun_<gap>` (the cited passing rerun
does not verify, for example `rerun_revision_mismatch` when it observed neither the
submitted checkout nor an unchanged work set, with that remedy rather than advice to
rerun what already passed), `later_run_unrecorded`, `nonzero_exit` and
`later_run_failed` for a passed claim kept as failed, and the gap of a failed claim
without a verified failing receipt. `omitted_failed_check` likewise names each
omitted receipt with its program and exit code. Only the explicit failed
assignment remains when nothing can close the failure. The result receipt returned
to the worker includes `node_status` and lists every check's recorded `outcome`
with its `claimed_outcome`/`evidence_gap`, and `closed_by` for a closed failure
(below).
`evidence_gap` codes (`assess` in `crates/cortex-core/src/lifecycle/worker_checks.rs`):
`tool_call_ref_missing`, `tool_call_ref_unknown`, `ref_already_cited`,
`ambiguous_ref`, `call_incomplete`, `nonzero_exit`, `zero_exit` (a failed claim
citing exit 0), `unexpected_exit` (a passed claim whose receipt did not end with its
stated `expected_exit_code`), `expected_exit` (a failed claim whose receipt ended
with its stated `expected_exit_code`), `command_unrecorded`, `trivial_command`, `revision_mismatch`,
`later_run_failed`, `later_run_unresolved` (below), and `foreign_attempt`: an
otherwise unknown reference that is a command receipt of another attempt of the
same task (a dependency continuation's `command_receipts`, a restart checkpoint or a
resumed session). `worker_checks::classify_earlier_attempt_refs` names it with the
eligibility rule (`EARLIER_ATTEMPT_RECEIPT_RULE`) in the check's blocker; it never
binds or verifies the earlier receipt, and receipts of other tasks are never
consulted. A result receipt, and a `check_only` reply with `would_accept: true`,
list each claimed pass the runtime records as unverified, with why, in
`unverified_claims`.

When checkout validation excludes the only receipt with a cited reference in
this attempt, `native_results` reports `checkout_mismatch`. The receipt may lack
a checkout binding or its binding or working directory may differ from the
assignment's. Multiple excluded receipts with that reference give `ambiguous_ref`.
The claimed pass remains unverified. Reconcile any earlier effects before deciding
whether a fresh check is safe and necessary.

### Verification runs after approval

Verification is not run concurrently with review. The native driver starts the
plan's verification commands only after an independent APPROVE on the exact plan
revision, reviewer assignment and project digest, and after worker teardown is
confirmed. A failed command on that approved digest follows the targeted or
coordinator repair path and its limits
([failed verification routed by what failed](#failed-verification-routed-by-what-failed));
it is never softened into a diagnostic pass. A
REQUEST_CHANGES, replan, rebound review or digest drift means verification runs
for the new approved binding.

The runner records `CHECK_EXECUTION_STARTED` for each literal command before
launch. This neutral execution marker is diagnostic metadata, not a
`VERIFICATION_*` lifecycle event; it cannot close a deferred check without
authoritative passing verification on the approved digest. Closure binds
execution and the gap author to that same current digest, regardless of
publication ordering.

### Failed verification in an Automatic sprint

In an Automatic sprint, a failed final verification returns the task to bounded
planning with the failed command identities retained in runtime evidence. The
coordinator must keep every failed or unresolved command in the repair plan.
The runtime runs the repaired assignment and the exact verification command
again, preserving the original failed receipt and requiring a later complete
passing receipt before completion. Omitting a failed command is refused. The
repair budget is bounded by the existing verification-repair limit, after which
the task pauses with the failure and evidence exposed to the owner. Automatic
continuation never turns a missing, failed, truncated or unobservable check into
a pass and never waives independent review, permissions or final verification.
An outcome caused by the verifier's environment (an incomplete run, exit 126 or 127,
a full disk, or a failure of a command a worker passed identically on the same
checkout) can be transient. The runtime retries a transient outcome once,
rechecks it after 1, 2, 5 and 10 minutes, then runs the bounded technical recovery
consultation. Exhaustion goes to a bounded delivery decision about the
remaining work without asking the owner to choose retry mechanics
(see the verifier environment in
[task lifecycle](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder)).
If an earlier command in the same run has already produced a genuine failure,
that receipt goes to repair together with the environmental diagnostic.
Commands that have yet to run remain required. A failed verification carries
its `failure_key` for the strategy ladder.

#### Failed verification routed by what failed

The runtime preserves each failed command's receipt and exit status. It records
test output markers (`named_test`) or an ordinary unsuccessful command
(`command_failed`) without assigning a cause. The coordinator chooses a worker
to diagnose the failure. The worker identifies the affected inputs and QA
chooses how to investigate suspected instability, for example by isolating one
test or comparing its inputs. A successful diagnostic cannot discharge the
failed verification command. A named assertion failure goes to the coordinator
on the first attempt, even if another run might pass.

A timeout or memory-pressure signal still permits one exclusive retry of the
affected command if no other command has already failed. The resource gate
requires the heavy slot to be free and the host to be clear of memory pressure.
The runtime records the initial receipt and reason in `VERIFICATION_RERUN`.
Timeout signals include a verifier deadline, exit 124, a timed-out stage, or
test failures that all report elapsed deadlines. Memory signals include
allocation errors or a kill outside a detected time limit. A test name alone
cannot establish memory pressure. A successful technical retry must meet the
same receipt and source checks as any other required command.

For older failed suites, `verification_failure.flaky_tests` can show up to three
recorded pairs of original and retry references, with bounded command and
scenario previews. Each pair must match a completed successful retry in that
suite. The other failed checks remain required.

A repeated memory-pressure signal on the exclusive rerun requires diagnosis before product changes. The recovery context identifies the original command and rerun receipts, their reviewed snapshot and the latest confirmed matching failure in the current owner input window. Missing measurements stay explicitly unobserved. The marker alone cannot establish the cause. When the same command and exit code recur, the coordinator chooses the next approach and the first repeated scenario requires a read-only diagnosis. Earlier successful checks on other snapshots cannot discharge any of the required suite on the final revision.

**Base comparison.** Named tests skip automatic base replay. For other ordinary
command failures, the runtime compares the failure once per command against a
private export of the task's recorded base commit when available. It records
`VERIFIER_BASE_CHECKED` with the verdict and any reason the comparison could
not run. A matching signature adds `matching_base_failure` to the command
evidence. The worker must still determine the cause. The comparison cannot
identify a faulty verifier by itself or prescribe a repair.

The coordinator receives failures through `VERIFICATION_REPAIR_UNROUTED`.
The original verification event, command, receipt, exit code and bounded diagnostic
excerpt accompany the failure. Project paths from panic locations, compiler reports
and test output are hints. A path covered by a current branch still requires a
coordinator decision (`coordinator_diagnosis`). Other reasons identify incomplete
observations (`incomplete_check`), missing paths (`no_failing_file`) or files outside
the plan (`unowned_files`).

The coordinator can assign QA or debugging work through a scoped plan, use the
diagnosis to assign a repair, or ask for an indispensable owner decision. The
runtime validates the plan, permissions and remaining attempts. Resubmitting the
failed command without a changed input is refused. Replanning and re-reviewing
the same bytes cannot start it again. The native verification intent records the
prior failure and the changed checkout observation or intervention that permits
the recheck. A missing, incomplete, unbound or truncated outcome cannot pass.

The coordinator capsule lists the decisions since the last pass under
`verification_failure.targeted_repairs`. Existing `VERIFICATION_REPAIR_ASSIGNED`
records retain their original retry ordering and limits. New failures create no
repair nodes from file names. All mandatory checks still apply to the final revision.

#### Repeated failing scenario: diagnosis before the next fix

A failed command is identified by its argv, its exit code and the scenario that failed
inside it (`failure_scenarios` on `VERIFICATION_FAILED`: the failing test name from
`test <name> ... FAILED`, TAP `not ok` or `FAIL` lines with the normalized panic message
of that test, or the `test-fast: stage=` or `restart-failure: deadline` marker when no
test is named). Process ids, durations, temporary paths and hashes are masked, so the
same test failing with another process id is the same failure, while another test of
the same command is a separate one (the strategy ladder fingerprint carries the scenario
too). The history is the whole task and survives new plans, retries and continuations.
The second failure of one scenario records `VERIFICATION_DIAGNOSIS_REQUIRED`.
The coordinator capsule shows the command receipts, observed results and bounded
excerpts in `verification_failure.diagnosis_required`. The coordinator chooses
the diagnostic approach, assignments and dependencies. The accepted plan records
the exact repeated-failure event IDs. Later failures of the same scenario
continue through the ordinary recovery path with the retained evidence.
A command whose output names no scenario keeps the plain argv and exit-code identity and
owes no diagnosis.

### Check history and current outcome

A long attempt often runs the same check several times: it fails, the worker
fixes the code, and the rerun passes. The runtime keeps that run history
separate from each check's current outcome
(`current_outcomes`, over `command_history`, the
attempt's gateway command runs in `TOOL_AUTHORIZED` order).

Verification subprocess output is streamed from its temporary file into the
private large-output store, preserving the complete bytes. The tool event
carries a bounded tail excerpt and the output record ID, rather than the full
log. The excerpt is display-only; the retained output remains the complete
verification evidence. Existing exit-code, interruption and project-integrity
checks still determine whether verification passes. Each retained verification
receipt (`retain_check_tx`) keeps, besides `complete` and `exit_code`, the run's
`failure` (for example `timeout`, `command_signalled` or an unavailable sandbox) and
`signal` from the runtime's own output receipt of the same run, null when that
receipt names none; `VERIFICATION_FAILED` carries them to the coordinator and the
task's pipeline document, and the owner's stop notice names the failure with the
exit code. Earlier receipts kept only `complete` and `exit_code`, so a timed-out
command read as a bare "no exit code".

A verification command the kernel stopped inside its own memory budget (see
[host memory and heavy commands](../task-lifecycle/index.md#host-memory-and-heavy-commands))
is recorded as `failure: command_out_of_memory` with `complete: false`. The runtime
classifies it as the environmental reason `out_of_memory` (the host ran out, not the
reviewed work): one identical rerun, then the environment wait and the runtime's own
pause, never a replan of the work. Only the kernel's own counter is that evidence. A
userspace memory-pressure killer (`systemd-oomd`) sends SIGKILL without setting the
counter, and its decision names a cgroup rather than the dead member, so a signalled
direct child is not attributed: it keeps `failure: command_signalled` with its signal
number (a deadline keeps `command_timeout`).

A command's **identity** is its operation, exact `argv` and effective `cwd`;
`command_run` also includes its profile: `restricted` (a Guarded writing worker), `development`
(a host-writable writing worker in Development or Auto) or `read_only` (read-only roles and automatic
verification). Guarded writer commands run in the task's working tree; Development may select another `cwd`.
Eligible Development/Auto writer commands may use a non-private canonical host
`cwd`; that is distinct from an explicit `outside_command`.
An `outside_command` identity also retains its profile, `outside_confirmed`. Closure compares exact argv/cwd across `command_run` and `outside_command` in either direction; the approved outside route necessarily has a different profile. Within one operation the profile must still match. Both receipts retain their original operation/profile. This exception does not grant permission to run either command. Legacy `command_run` receipts without `cwd` map only to the task root and
restricted profile. An `outside_command` receipt records its `cwd` too. A receipt without
`argv` (or an `outside_command` receipt without `cwd`) has no identity and
matches nothing. A run the gateway rejected before executing it
(`TOOL_REJECTED`) is not history. Neither is a call the runtime settled as
provably never launched (`settled`, `launched:false`, `outcome:"not_started"`,
failure `command_not_started`: its payload never left sandbox preparation): it
does not keep an earlier failure open and is not a later run of the same command
(`never_launched` in `crates/cortex-core/src/lifecycle/worker_checks.rs`). A settled
call with an unknown outcome still counts as an unrecorded later run.

**Revision binding.** A passed run must have checked the work it is cited for. The
check's `revision_binding` says which guarantee holds:

- `{"kind": "checkout"}`: the whole checkout's digest (every deliverable file,
  tracked or untracked, not Git-ignored) was the same before launch and after
  exit (`revision_digest` on the receipt) and equals the digest observed at
  submission. The check ran against exactly the submitted project.
- `{"kind": "work_set", "work_set": [...], "digest": ...}` (ordinary commands and confirmed outside commands run inside the project):
  the checkout changed during or after the run, but the run's **work set** did
  not. The work set is taken in the transaction that records the command's start:
  the assignment's declared scope entries plus every path that assignment's own
  tools (`project_write`, `project_edit`, `project_delete`, `project_mkdir`)
  recorded so far, across its attempts (`worker_checks::work_set_tx`). The host
  hashes the set's deliverable files (Git-listed tracked and untracked files under
  each entry, plus each literal entry, with mode and link targets;
  `crates/workspace-service/src/native_work_set.rs`) before launch and again once
  the process ended and its receipt settled, and retains both
  (`NATIVE_CHECK_WORK_SET`). A pass binds this way only when both observations are
  equal, the set hashes the same at submission, the record belongs to the
  submitting assignment, and that assignment's tools wrote nothing outside the set
  since the run started. Completion re-establishes the binding from the retained
  record and the recorded result.

Without either, the pass is kept unverified with `revision_mismatch`. The work-set
binding exists because a shared checkout has concurrent writers: an Automatic
sprint runs other tasks' writers in the same folder, and a check that passed
against the worker's own unchanged files was refused every time another task
saved a file anywhere (in one owner store, an exact rerun passed three times while
another task wrote Rust files elsewhere, and the attempt was replanned).

Its limits are exact. It proves that the files of this assignment's declared scope
and its own tool writes are byte-for-byte what the check ran against. It does not
prove that files outside the work set were the same: a test that reads another
task's files, a shared dependency or generated code may pass against a state that
no longer exists, and the binding does not show that. Changes this assignment's
own commands (a formatter, a code generator) made outside its scope are not in the
work set either; a change inside it that was reverted to identical bytes within
the run is invisible, as it is for the checkout digest, and Git-ignored files are
outside both digests. No work set is recorded for a scope of the whole project
(`.`, `**`, an entry with no literal directory such as `*.md`), more than 256
entries, a nested checkout in the set, or more
than 20,000 files or 256 MiB; such a run binds only to the whole checkout, as
before. In a plain folder every entry must be an existing named regular file.
A directory, pattern, missing file or unreadable entry prevents binding the set.
The outside supervisor retains both digests before publishing its terminal status,
so a background settler can import the original observations after restart. None of this
weakens what is accepted later: the independent review binds the task's own files
(or the whole checkout when there are too many of them), and final runtime
verification runs the plan's commands against the real checkout while that binding
holds, so a cross-task breakage still fails there.

An evidence auditor can compare an individual verified check in a retained
same-task execution report with the current files. The comparison uses the
receipt's original checkout or work-set binding. It returns `same`,
`changed` or `insufficient`. The latter covers a missing binding and
an incomplete current observation. The comparison can establish that the
files still match even when a textual diff would be truncated. The test
outcome and the overall outcome of the earlier assignment remain distinct.

- **A failure stays in the result.** A `failed` check is always recorded as
  `failed`. It stops failing the assignment only when it is **closed**: its
  cited run is a verified failure (a complete receipt with a nonzero exit and
  complete retained output), and a `passed` check of the *same* result cites a
  strictly verified matching run (same argv/cwd, with the cross-operation exception above) that is later
  than the failure and is still the latest matching run in the
  attempt, with no later command run of the attempt whose identity is
  unrecorded. The closed check then carries `closed_by` with the closing
  `tool_call_ref`, in the node result, the `worker_result` event and the
  receipt.
- **An unproved inline shell can close its failed history, not verify a check.**
  Cite the original receipt as `failed`. Describe the rerun in the report; do
  not cite it as `passed`. The latest exact rerun must have a unique receipt
  with exit zero and intact complete output, and it must bind to the submitted
  checkout or an unchanged work set. An unknown later command still blocks
  closure when only a work-set binding is available. The runtime derives
  `closed_by`, `closed_as: "runtime_observed_inline_rerun"` and the rerun binding;
  it keeps the original check failed in history and creates no passed check.
  `rerun_trivial_command` points to this citation route when the inline rerun
  was cited as a pass, and `inline_rerun_unbound` asks for a newly bound rerun
  when closure could not be established. Use a direct command to verify the
  real check. Review and final verification are unchanged.
- **A mistyped command line is not a failed check.** When a run's own output
  shows the check never started because its command line was mistyped (a usage,
  unknown-option or file-not-found error for the command itself), the worker does
  not cite it as a failed check: it cites the corrected command's own receipt
  and describes the mistyped run in the report. The run stays in the attempt's
  command history; nothing closes it or infers a pass from it, and a test, lint,
  type check or build that ran and reported failures is always a real failed
  check. The advertised `checks[].outcome` description says so. Once a
  submission has cited the run as a failed check, the next rule applies.
- **A presented failure cannot be dropped.** After schema validation and
  before the situational-skill, `.gitignore` and check gates, every new
  `result_submit` retains, in its own transaction, each gateway receipt it
  cites as a passed or failed check that is a verified failed run of the
  attempt or a run of the attempt without a result yet (a
  `CHECK_FAILURE_PRESENTED` runtime event; `record_presented_failures`).
  Refused submissions count. A later submission must cite each retained
  receipt that is now a verified failure again with outcome `passed` or
  `failed`, also with `assignment_outcome: "failed"`; otherwise it is refused
  with `omitted_failed_check` before anything is recorded or published, and the
  channel stays active. Omitting it, relabelling it `not_run` or `unverified`,
  or citing an unrelated passing argv does not count. The retained failure is
  then closed as below, retracted, or reported in an explicitly failed
  assignment. Commands never cited as checks (an incidental search that exited 1),
  and foreign, unknown or non-command references, are not retained.
  `open_failure` also re-derives the omission when a result is recorded.
- **An own exploratory probe can be withdrawn.** A failed check of the worker's own probe whose failure was expected or uninformative (a 404 for a resource that should not exist, a throwaway diagnostic) may carry `probe_withdrawn: <reason>`. It must cite its real nonzero, verified receipt; the submitted outcome stays `failed` as history, the current outcome is `retracted` with `retracted_by: probe_withdrawn`, never `passed`, and reviewers see the reason. A project test, lint, type check or build failure must never be withdrawn. One cited 404 probe once turned an approving review into a failed assignment (2026-10-22).
- **An own-probe invocation error can be retracted.** A standalone `python` or `python3 -c` probe that the worker wrote, with only `-B`, `-I` or `-S` flags, may fail with a Python syntax error, a regex or assertion error from a literal `re` pattern, or a statically provable wrong literal-data expectation. Its complete retained output must show that error, and the probe must not import `pytest` or `unittest`. Such a failed check may carry `invocation_error: {corrected_by, reason}`. `corrected_by` must name a `passed` check of the same result with the same name, a verified receipt of the same attempt, the same operation, cwd and profile, a different argv, and a later order than the failure. No later run may be unrecorded, or be of the failed identity and not pass, and each correction is cited by exactly one check. A syntax correction may change the probe freely if it still parses. A regex correction may change exactly one pattern literal; every other assertion and product call must stay the same. A literal-data correction may change exactly one expected literal in an equality assertion, with the rest of the AST unchanged. The original comparison must be statically false, all corrected comparisons true, and complete output must show a `<string>` `AssertionError`. This shape allows only single-assignment bindings, literal values, earlier bindings and unary `len`, `sorted`, `sum`, `min`, `max`, `all`, `any`, `abs`; no imports, IO, product calls or dynamic execution. Probes are bounded to 8,192 source characters and this literal-data shape to 256 AST nodes. Other languages and unprovable expectations remain ineligible, rather than trusting the worker to waive a failure. The submitted outcome stays `failed` as history, the receipt carries the runtime-derived `retracted_by`, and the current outcome is `retracted`, never `passed`. A retracted check does not fail the node, and both receipts stay in the command history. The reason is an attributed claim for independent review; the runtime does not judge whether the product is correct. Test, lint, build and other project-command failures, and runtime verification, cannot be retracted. A submission whose `invocation_error` is not eligible is refused with `invalid_check_retraction` before anything is recorded.
- An optional `gh run view ID --json ...` query refused for the unsupported `runNumber` field can be superseded by a verified passing query changing only that field to `number`. Retained push and dispatch output must identify the repository, branch and run. When the push abbreviates the commit, an earlier status observation must independently match the full SHA and run identity. The final status must report completed success. The original error remains failed history. This rule does not apply to a command required by the plan or to runtime verification.
- **A supported correction supersedes a mistaken invocation.** A check may carry `command_correction: {corrected_by, reason}` instead of `invocation_error` when its own command was mistyped. The `corrected_by` receipt must be a `passed` check of the same name, with a different argv, in the same attempt, operation, cwd and profile, and later than the failure, under the same binding and output gates as the own-probe retraction below. Eligible mistakes are the standalone `python`/`python3` probe errors listed below and a direct Python script's argparse startup error: exit code 2, complete output consisting only of argparse usage and an `unrecognized arguments` or `the following arguments are required` error. The correction must keep the interpreter, its flags and the script path, and may change the arguments. The failed check stays `failed` as history with the runtime-derived `superseded_by`, its current outcome is `superseded`, and the original argv never passes. Shell and module wrappers are not eligible. Real project test, lint and build failures, and runtime verification, cannot be superseded.
- **Whole-tree whitespace diagnostics can be attributed to siblings.** A direct whole-worktree `git diff --check` (exit code 2) whose complete output names only paths reserved by non-review writing sibling nodes of the same plan revision, including siblings that already finished, is recorded as `not_attributable` with those sibling node identities. The original outcome stays `failed` in the history, and a `not_attributable` current outcome is not an open failure. Any unrecognized diagnostic line, path outside those reservations, path in this attempt's own scope, explicit successful own gateway write, read-only or other-revision node, or runtime verification keeps the failure open. The attribution is coordination evidence for the reviewer and does not establish that the working tree is clean.
- **An independent reviewer can assess a corrected driver.** A worker can name
  the criterion, explain why the original driver failed and cite a verified
  passing run of a corrected driver on the current checkout. The reviewer
  considers each failed receipt and its proposed replacement. The result
  preserves the original failures and the reviewer's decision. Other criteria
  still require their own evidence.
- **Ambiguity keeps it open.** A rerun with a different `argv` or `cwd`, a
  weak or uncited pass, a failure without its own verified receipt, a later
  run of the same command that failed or has no established result, or an
  unrecorded later run all leave the failure open. A later nonmatching run with a recorded identity does not affect the closure. New submissions are refused
  with `open_failed_check` before publication/channel revocation unless
  `assignment_outcome: "failed"` intentionally submits a failed node. A current failure is never turned into a warning.
- **The latest run decides for a pass too.** A cited, verified pass whose
  command ran again later in the same attempt is recorded `failed` with
  `evidence_gap: "later_run_failed"` when that later run exited nonzero, or
  `unverified` with `later_run_unresolved` when the later run has no established
  result, even when the later run is not cited.
- **Refusals name the missing evidence.** A claimed pass with an unknown or
  ambiguous receipt names the receipt problem. A nonzero exit is reported
  only when the runtime observed one in a retained receipt.
- **The runtime re-derives closure.** `TaskMachine.record_result` (also on
  recovery through `reconcile_results`) fails the node on any open failure. A stored `closed_by` counts only when
  it equals the closing ref derived again from the runtime's own receipts, so a
  retained result without it, or with a forged one, still fails. A stored `retracted_by` is accepted the same way, only when it equals the retraction derived from the receipts.

A reviewer may cite a failed fixture comparison and its later corrected invocation together. When the checkout and observed output match and only the final expected pair changed, the runtime retains the original assertion failure and records the revised expectation as unverified. Mandatory checks retain their own receipts.

Runtime verification follows the same rule: completion requires the *latest*
`VERIFICATION_PASSED`/`VERIFICATION_FAILED` event to be a pass for the current
revision. A failed verification recorded after an earlier pass is the current
outcome and blocks completion (`completion_verification_missing`). Earlier failed
verification runs stay in the event history and still count toward the repair
limit.

If a later verification command hits an environment blocker after an earlier
check has an observed failure, the runtime records both in the failed
verification. It returns for repair without retrying the blocked command.
The failed check, the blocked command and any unrun checks remain due.

**Older results are never rewritten.** Stored node results, `worker_result`
events and reports keep what an earlier runtime accepted. Reads through the task
context derive `evidence_strength` for each check under the current rule
(`verified`, `weak` with its `evidence_gap`, or `none` for a `not_run`/`unverified`
disclosure), so an older pass that, for example, relied on an engine `pwd` shows
as `passed` with `evidence_strength: "weak"`. Receipts written before `argv` was
recorded read as `command_unrecorded`.

At synthesis, a retained `not_run` or `unverified` check remains a gap unless
closed by the exact-command rule or the command-less compatibility rule. When
the gap declares a non-empty `command` as literal argv, a verified, still-current
`command_run` pass with exactly matching argv and the task's working
tree as its effective cwd in the same plan revision closes it, including across
nodes. The pass may come from the read-only profile, from the task's own writer profile (for a writing worker in
Development or Auto, the `development` profile), or from the Guarded writer profile (`restricted`); a `development` profile
pass never counts once the task is Guarded. A different cwd cannot substitute for that check. The runtime
reads argv from the cited `tool_call_ref` receipt and keeps the task and attempt evidence
checks.
Alternatively, a runtime-owned final-verification command closes a declared
command gap only with byte-for-byte identical argv, complete exit-0 execution,
complete untruncated retained output and a digest equal to both the gap author's
runtime-observed revision and the current reviewed project digest. Closure reads
the backing task-private output through no-follow descriptors: it must be a
readable owner-only regular file with one link, exactly the recorded byte count,
and stable identity and metadata throughout the read. Missing, shortened,
unreadable, linked or unsafe bodies keep the gap open; validation never repairs
or creates storage. For a reviewer,
the runtime completion event retains the reviewed `project_digest`; for an executor,
the exact attempt/report's `worker_publish` observation supplies the digest. Missing,
ambiguous or different author bindings leave the gap open. Execution may precede
the disclosure: unchanged digest bindings, not temporal order, establish eligibility.
The verification event, execution-start binding and output must belong to this exact
task and plan revision; model claims or unrelated worker receipts cannot supply
that runtime evidence. The runtime retains `closed_by` with the verification
command reference in the node result, preserving the original disclosure and
immutable report. Context and synthesis rederive closure from evidence, never
trust a stored `closed_by`. Failed, pending, ambiguous, missing-start, stale or
truncated evidence keeps the gap open. A
reviewer's later-recorded gap closes only through authoritative verification on the same approved
and current digest; diagnostic starts cannot close it. A
same-name passing check in the original node or one of its later fix nodes does
not override a different or missing command. For a legacy gap without a
command, the compatibility rule allows a same-name passing check in that node's
fix lineage to close it; a same-name result on an unrelated node is
insufficient. An `outside_command` has a separate working directory and cannot
close a command-bearing gap by argv alone. Every remaining synthesis
`not_verified` item requires the gap's exact check name and a nonblank concrete
blocker.
Command verification runs literal argv in the read-only host profile
 in every access mode. The host and HOME are read-only except
the tool-cache allowlist; the scratch below the project's `.tmp` is private and writable (the system `/tmp` is not); the command has its own
PID namespace; the protected control plane is read-only and the task store is masked; only
the project's git-ignored directories (caches, builds, installed dependencies) are writable.
The check records the `read_only` profile. Credentials are filtered from the environment,
but the owner's network is shared, as for every owner command. Missing isolation, failed
commands, incomplete output or a changed project digest cannot establish a pass. Each
command runs until it exits, with no runtime time limit; stopping the task ends it, and that
interrupted run cannot establish a pass.

Verification argv contract. `plan.verification` is one top-level field of the plan, not a
property of each task. Each entry is one literal argv command (an array of string arguments,
no shell); `plan_submit` needs at least one task and at least one verification command.
Submission rejects shell syntax before any work starts. The coordinator may call
`verification_submit` only after a runtime verification failed and the work itself is
correct: it replaces the verification commands and verifies again without redoing the
reviewed work. Wrong code requires a new plan. Any failed command of the failed
run that the revision no longer contains, whatever the list length, is recorded
in `VERIFICATION_REVISED.dropped_failed`. Ordinary repair plans carry every
unresolved final-verification argv into the next revision. Completion requires either a
complete passing runtime verification of the exact removed argv or an answer to
a task-global question asked after that removal (`completion_dropped_failed_check`;
the planning prompt tells the coordinator to ask which way to go). Answers to
older questions, unknown questions and worker-local questions do not acknowledge
removals. A one-for-one corrected command is a replacement, so the failed command is
recorded as dropped too, and cannot erase an earlier removal. The policy does not rest
on recognizing weak commands: only the same argv (a re-run) clears a failed check. Any
different command that replaces it, however strong or weak, leaves the failed command
as an open obligation, so the task cannot complete until the exact command passes or the
owner answers a task-global question about the replacement. Outside Automatic
sprints, a completion attempt with an unresolved failed check stages one question
about the missing input or scope before another synthesis can start. Answering
that clarification does not waive the check. A retry reply, worker-local answer
or a new ordinary plan also leaves the obligation open. As an
extra signal, a
new command that the plan did not already contain and that the evidence classifier
treats as checking nothing (`true`, `:`, `echo ...`, `sh -c ...`) is refused outright as
`verification_trivial_replacement`. At plan acceptance, a plan whose verification
contains such a command is refused as `verification_trivial_command`. Plan verification
refusals identify the first rejected `plan.verification` index and list independent
failing indexes with stable reason codes, without including command arguments. The
shared syntax validator provides the same indexed detail for `verification_submit`;
its existing replacement rules remain unchanged.
Twice a desktop placement check that failed only for environment reasons was removed
and the task completed on lint and unit tests while the popup it should have checked
still moved (2026-10-20/22). Runtime verification runs in one fixed sandbox; the
`verification_submit` contract tells the coordinator that no user consent, permission or
mode changes it.

Reconciliation no longer asks for `replan_request` only to close retained `not_run` or
`unverified` checks; the coordinator lists each in `not_verified` with its blocker and
replans for verification only when the user asked for that check or an unverified changed
surface puts the requested result at real risk. Evidence-only replans made one task take
8 revisions (2026-10-22).

On a `synthesis_gaps_undisclosed` refusal, `required_not_verified` names only
items missing from that submitted list. When it fits the response bound,
`all_required_not_verified` gives the complete current set; if not, the response
provides `all_required_not_verified_omitted_count` instead of a partial list.
Keep recognized entries and add only the missing names. The bounded
`required_not_verified` capsule field is the full checklist preview, not this
missing-only refusal field.

Completion of planned work requires current completed nodes, an approving review
(or the runtime's `REVIEW_NOT_REQUIRED` record for an unchanged project), complete passing
verification for the exact plan/project revision, intact reports, synthesis and no
live or unknown worker session. Runtime pipeline editions project the durable state;
the pipeline is one newest-first Markdown file and other reports remain immutable.

For a simple informational question, the coordinator reads relevant files and
submits an answer without a plan or workers. The runtime records the answer and
leaves the task [answered](#answered-tasks); it does not complete or close it.
Any plan revision, node or worker provisioning disallows this path unless the
plan was an [answer plan](#answer-plans). There are three
exceptions for work that was planned as changes. First, the user answered a runtime stop question, or a question
asked after verification, by choosing to finish. Second, a new user message
reopened a task that had reached `COMPLETED` through ordinary steering (not
Workspace's **Return for rework**), and since that `TASK_REOPENED`
event no plan was accepted, no assignment or replan was created, no node is
pending or running, and no worker was provisioned outside an earlier
assignment. Third, a user message was applied after the current revision's
latest verification passed, returning it to planning before completion, and
since that verification no plan, assignment, replan or verification repair was
accepted, no node is pending or running and no worker was provisioned outside an
earlier assignment; that answer completes only if the revision still passes
every completion gate (see
[steering after verification](../steering-and-questions/index.md)). The runtime
derives all three from its own committed events, never from the coordinator's text. `COMPLETED` is reached only through the runtime's
completion checks. So a follow-up question about finished work gets a direct
answer; before this, it ended blocked with
`structured_proposal_missing`. Once a reopened task accepts a new plan, that
revision again needs its review and verification. The PLANNING prompt offers
`answer_submit` only when the runtime would accept it. Project mutations stay
unavailable to the coordinator. A direct informational answer never reaches the
review stage.

### Answer plans

`plan_submit` carries `plan.deliverable`, `answer` or `changes` (the default). A
request whose deliverable is information that the coordinator cannot establish
with its own read tools, for example facts from a stage server over read-only
SSH, is planned as `answer`. The runtime records the deliverable with the
accepted plan and owns what follows:

- Every worker of the plan is read-only: the runtime marks each node read-only,
  so there is no write reservation, no `project_write`, `project_edit`,
  `project_delete` or `project_mkdir` and no `outside_write`. Reads and the
  commands the task's access mode already allows (for example read-only
  `outside_command` over SSH) stay available. `plan.verification` is `[]`.
- No independent review, verification, synthesis or report runs, because the
  plan changes nothing. When the last worker finishes, the runtime records
  `ANSWER_PLAN_FINISHED` and returns the task to the coordinator with the
  workers' reports.
- The coordinator then answers with `answer_submit`, which is accepted after an
  answer plan once every worker finished. The answer must list in
  `not_verified` what the reports could not establish.
- One more answer plan for the same question is accepted only with
  `plan.missing_piece`, which names what the first could not establish. A third
  is refused (`answer_plan_replan_limit`) and the coordinator is told to answer
  from what is known. `plan.missing_piece` is refused on a first answer plan or a
  changes plan; a blank value is invalid. The count restarts when the owner writes again.
- When a read-only worker of the last allowed answer plan failed (every node
  ended and at least one failed), `answer_submit` is accepted on the grounds
  `answer_plan_partial` instead of leaving the coordinator in a dead end. The
  answer must list each failed node and each cancelled, never-started dependent
  by its exact case-sensitive ID in `not_verified` (an unlisted one is
  refused `synthesis_gaps_undisclosed`) and the runtime appends the usual "Not
  verified" section. A failure in the first answer plan keeps the ordinary route
  (a second answer plan) and the direct answer stays refused.
- Returning to `changes` preserves mandatory outcomes inherited from earlier
  changes unless the owner excluded them. Investigation-only outcomes can
  fall away. Independent review, verification and synthesis still apply.
  Automatic continuation requires a changes plan.
- A partial answer and its informational follow-ups disclose missing work
  separately from gaps in checks. Closing through an answer still requires
  confirmation for claimed external results. An explicit owner decision to
  close unfinished work can leave that result marked incomplete.

A request that asks for an answer and for changes is planned as `changes`.

### Answered tasks

An accepted answer, whether Direct or from an answer plan, leaves the task open
and idle instead of completing it. The runtime commits, in one transaction, the
`ANSWER_SUBMITTED` record, the answer in the conversation, a `TASK_ANSWERED`
record and the state `WAITING_USER` with the blocker `answer_delivered`. This
reuses the existing owner-wait state rather than adding a lifecycle state: the
projection already maps it to the `waiting` phase and the runtime schedules
nothing for it (no coordinator, workers, review or verification, and no
driver polling). The answer is not certified, so nothing about it is a result to
accept or a task to close.

Workspace shows an answered task as waiting for the owner (needs attention, wait
reason `answer_delivered`, "Answered, waiting for your reply"), never as
completed. The owner's next message continues the same task through the
ordinary steering path (the state is not a boundary, so the message restarts the
coordinator with it). A follow-up question may be answered again with
`answer_submit` and `informational: true`; a follow-up that asks for changes gets
a fresh plan with `deliverable` `changes` and full review and verification.
New steering received during a direct answer takes precedence over that
answer. A queued follow-up can continue an answered task at the turn boundary
without reopening an unrelated wait for a question.

### Closing after verification

Before completion, Cortex rechecks the regular file inputs recorded for direct
`/usr/bin/cmp -- FILE FILE` and `/usr/bin/diff -- FILE FILE` commands. If a
comparison input changes while the reviewed files still match, the runtime
keeps the approval and records the invalidated receipts. It reruns the affected
comparisons, commands whose inputs are unknown and checks still owed to peers.
The new pass links unchanged comparisons to their original receipts in plan
order. After a restart, Cortex checks each receipt against the owner epoch
recorded in its original pass. A missing receipt, a changed review binding or an unresolved effect
prevents certification.

When Cortex asks whether to close after independent review and runtime checks
have passed, an explicit choice to close applies to the current work only.
Cortex compares the approved review and the verified checkout with the current
checkout. When they match, it closes without another review or verification
run. After an edit, it names the paths it could identify and the prior result
and check receipts affected by the change. It reruns checks with changed or
unknown inputs. It can reuse a direct `/usr/bin/cmp -- FILE FILE` or
`/usr/bin/diff -- FILE FILE` result whose two regular input files have matching
retained identities. File paths resolved through symlinks and advisory command
scopes cannot establish reuse. Cortex discloses changes outside the previous
independent review and any unresolved checks. A failed rerun follows the
ordinary repair path, subject to the two dispositions below.

When an exact owner choice to close as is is already bound to this task and
revision, the runtime may close without asking the owner again if complete,
non-truncated failed checks are on files still matching the prior approved
review and no ordered delivery remains. It retains and names the failed
commands; this is an owner-authorized unverified close, never a successful
verification or a peer's result.

For other failed verification runs, a command may be handed to a peer only when
complete, non-truncated evidence ties its failure to recent observed bytes from
one uniquely matching active task on the same project, checkout and branch,
outside the source task's own writes and scopes. All unresolved commands must
be attributable before any transfer is committed. The recipient gets the exact
argv as a required check in its existing plan and must run and pass it itself;
the sender's failure receipt is not a pass and is never copied as the recipient's
result. Ambiguous history or prose alone cannot establish peer ownership.

An ordinary reply, a request to continue, or a request for new changes does not
authorize this exception. Unresolved checks still appear in the final answer.
The close decision does not certify later changes for a release or a dependent
handoff that requires independent approval.

Meaningful MCP operations, private-store tool cards, CUA calls and generic/titleless tool updates retain readable, expandable details. Logical tool IDs remain stable across lifecycle updates and replay. Credential redaction remains; a downstream terminal reference cannot be relayed as if it belonged to the incoming client's terminal namespace. Only actually exposed engine events can be forwarded—absent native events are never fabricated. Each worker has one timeline card with a fixed event budget of at most 13 updates, whatever its tool count, output or duration. Its complete activity lives in the durable Workers panel history, not in host timeline events. The coordinator's own tool cards share one per-task budget: after 150 distinct calls, further calls are counted on a single aggregate card, and failures keep their own card for another 50 calls. User questions and permission requests are never folded. See [bounded ACP event projections](../observability/index.md#bounded-acp-event-projections).

Engine processes run in the engine jail, whose launch-time writable project
mount for a writing worker can be broader than its runtime-declared assignment
scope; native subagents are disabled. The runtime gateway checks current
channel authority and declared assignment scope before each operation,
contains Guarded/Development commands and external MCP servers with Landlock, and retains exact
receipts. Worker access requests extend declared writer reservations only, not
the OS jail. See [permissions and containment](../permissions-and-containment/index.md).

## Worker questions and additional access

The worker-only `ask_question` contract reserves user questions for genuine
decisions only the user can make, not missing project access, permissions,
work paths or evidence available through runtime tools. Workers use
`access_request` for additional project paths and the existing scope/replan
routes only when decomposition must change; unavailable evidence remains an
explicit report limitation. The runtime does not classify arbitrary question
prose with keyword heuristics, and a question or answer never grants access.

A worker `ask_question` or coordinator `user_question_request` reuses an
ordinary owner answer only when the question text, optional topic, and ordered
option labels and details match exactly in the same task. The source question
and option positions govern matching for localized worker questions. Older
scalar questions without retained scope need a fresh answer. Only answers since
the newest reopen or owner message are eligible. Skill proposals keep their own
rules.

The runtime records `LOOP_BROKEN` (`kind: owner_question`) for each reused
answer and returns it in `answers` with its original batch position. If all
members already have answers, the reply is `outcome: refused` with
`error: question_already_answered` and no new wait. A mixed batch opens only
its fresh questions and resumes after the owner answers all of them. The
continuation carries fresh and reused answers in request order.

An obstacle the owner already settled is not raised again. A stop's or review's
owner decision that repeats one the owner answered in any revision since the
newest reopen or owner message (its text cites the answered question, names only
the same files, or uses mostly the same words) opens no second
`OWNER_DECISION_REQUIRED` and no `ask_owner` continuation: it is classified
`technical` (`rule: owner_decision_answered`) with the owner's answer in its detail,
and the result carries the disclosed `unverified` runtime check `Owner
decision applied: …`. This rule applies to the stop and review paths only. For a
failed execution node, the first `owner_decision` on a subject opens
`OWNER_DECISION_REQUIRED` and triggers a coordinator decision. If the same subject
recurs on the same node and revision after a retry based on either the owner's answer
or the coordinator's decision, it is classified `technical` (`rule:
owner_decision_repeated`) without a new trigger. The runtime matches the full
normalized blocker text; for older records without a subject digest it falls back
to the display summary. Missing access whose owner action for the same service was
resolved or dismissed twice (`ACCESS_REPEAT_LIMIT`) opens no third action: the
failure is `technical` (`rule: access_repeats`) and the node's result discloses
`Access to <service> not available`. Both record `LOOP_BROKEN` (`action:
disclosed_limit`). A rate limit (an HTTP 429 or a rate-limit phrase in the worker's
words, the recorded texts or a service command's output) is an outage for any host
and beats a missing-access reading of the same evidence: a built-in endpoint is
rechecked as before, any other host gets a time-only wait (`probe: timer`) that ends
after its backoff (`EXTERNAL_WAIT_ENDED` reason `backoff_elapsed`) and retries the
node without contacting the host. "Disk quota exceeded" is not a rate limit.

Every worker brief carries `user_question_language: en`. The worker writes
questions, options, explanations and all other authored messages in English.
The owner-facing question uses the current chat language and retains the
meaning and option order of the worker's original question. The coordinator's
own questions use the selected chat language directly. Exact commands, paths,
identifiers and source quotations retain their original text.

The route registers an assignment-local wait and returns promptly. The worker ends its turn without publishing an incomplete
result. Once a real answer is recorded, the runtime sends it as the next prompt
to the same assignment, attempt and retained healthy engine session. Sibling
assignments can continue; the coordinator is not restarted and need not submit a
replacement plan for this normal flow. A declined, expired or text-only host
delivery leaves the wait open. Multiple open worker questions require explicit
selection. Stop, cancellation, replan, ownership changes or loss of the owning
session can cancel or orphan a wait; a lost process may require replacement
rather than seamless continuation.

On restart or adoption from an earlier host, the runtime preserves the current
worker question across retry. When the replacement for the same node asks the
same question with the same options, it receives the recorded answer even if
the owner answered before that worker started.
If the previous worker's exit is still unconfirmed, Cortex retains the answer.
Once the service observes the exit and settles outstanding effects, it resumes
the interrupted execution or review phase and delivers the answer on the new channel.

A recovered, current-epoch worker channel can lack retained engine-session
metadata. Ordinary tools remain available under their normal authority checks.
A question on that channel is refused with `worker_question_session_required`
before creating a request or changing task state. Owner-wide decisions use the
coordinator's `user_question_request` or `question_routing` route instead. Access
requests also require a retained session for their decision continuation.

Without active node waits, the execution/review scheduler skips question delivery
and access reconciliation, reusing its single-snapshot context and cheap change
fingerprint. A live worker with an open access wait is an exception: its persisted
`retry_at` is rechecked by the same waiting session when due, so an active-writer
conflict cannot leave the worker parked after its timer. Periodic idle passes remain
write-free. A current running node
conservatively reserves its declared paths even before an assignment binding
exists; stale unbound revisions do not hold those paths indefinitely.

The worker-only `access_request` route asks to add exact project-relative paths
to the worker's declared assignment scope. The runtime grants the complete
request automatically only when all paths pass safety and role checks, queued
and applied owner deny-write restrictions, and current writer-reservation
checks. Existing grants and plan scope remain unchanged; no partial grant occurs.
A refusal parks only that assignment for a runtime decision continuation, never
a user access question. Ordinary writer conflicts wait one second before their
first recheck and four seconds between unchanged rechecks. Those rechecks
leave the original wait event intact until the decision changes.
The live worker session wakes and reconciles the wait
without sleeping under a database lock. A due wait is therefore processed even
when the task has no other runnable node.
Scheduling can deliver a check later than its deadline; there is no catch-up
busy loop. A successful check grants transactionally and continues the same
healthy session. A queued review yields on a scope expansion from the same
assignment whose existing reservation holds up its admission. Active review
inputs and competing writer reservations still apply. The expanded scope is
checked again before review enters. If workers hold files that each other
needs, the runtime returns an `access_deadlock` decision so a worker can change
course.
An access request blocked by a live writer can name the holding task, assignment
and requested paths that overlap. The holder sees the waiting assignment when
it reads the first page of that exact text file through its own channel.
Both views require a shared checkout, project binding and owner. They carry
reservation metadata only and never add write authority. The waiter resumes
through the existing access decision once the holder releases the file and
the request clears the policy checks again. The owner can open the holding
task from the file wait and see which step holds the path. Workspace shows the
latest open wait. For a review-entry wait it rechecks the blocking task and
displays the paths that currently overlap, clearing the notice when review can proceed.
A step waiting for another sprint member to settle its work shows the peer task
in the sprint queue. Its own requested paths stay out of the notice.

Through `shared_file_coordination`, the waiting worker can ask the exact holder
whether the file interface will change or when to recheck. The holder can pull
its inbox and select a structured reply, which the waiter can read from its own
inbox. Cortex binds both sides to their current attempts and keeps the exchange
with the waiting task. Clarifications use fixed questions and answers. They start
no model turn and leave the reservation in place. The existing access decision still controls
when the worker can write.

When independent assignments cannot use separate checkouts for an overlapping
file, Cortex can appoint a single writer and give the other assignment a
proposal scope for that file. That worker can keep working on its independent
paths and submit a concrete proposed edit through `shared_file_coordination`.
The writer can discover an incoming proposal on the first direct text read of
the file, read it during the active turn, and take responsibility for the
change. The receipt records responsibility only. The writer must still make
and verify the change under its own authority. Cortex retains an outstanding
proposal for the coordinator if either original attempt is no longer available,
or if the writer can no longer edit that path. The coordinator can retrieve
the original proposal and its assignment identities during its next normal turn.
Private/non-canonical/unsafe paths, owner deny-write policy and read-only roles
return runtime denials immediately, without retries. Authority loss cancels or
orphans the continuation.

Access waits never create pending user questions or synthesize user answers.
Retained pre-fix access cards are cancelled and policy is rechecked by the
runtime; late card answers cannot grant access. No decision overrides private
paths, deny-write policy, read-only roles or live writers. A ready grant is
revalidated before continuation. The complete request remains all-or-none.
After denial the worker may use an allowed alternative, issue a new logical
access request when conditions change, or use scope/replan for a replacement
decomposition; it must not replay a refused action.

A granted extension reserves additional paths to coordinate parallel writers.
The ordinary assignment reservation is not a gateway write boundary. It does not
remount or widen the OS jail, command mounts or read scope, and native-tool actions
remain subject to existing jail, role and owner-policy boundaries. The logical wait fences Cortex gateway writes, command starts and
publication while active, but is not a universal freeze of arbitrary native
edits. See [permissions and containment](../permissions-and-containment/index.md).

Steering fences existing workers before replanning. A coordinator scope, replan
or escalation request enters `RECOVERING`; the coordinator ends that turn and
does not submit a plan until the runtime has stopped workers and requests a
replacement plan. RECOVERING cancels and terminates only the assignments that were live when the stop or replan cancelled their nodes; completed and failed assignments are left alone (see [recovery cancels only live assignments](../failures-and-cancellation/index.md#recovery-cancels-only-live-assignments)). Worker questions and additional-path access requests instead
create assignment-local waits: they park only the requesting worker and do not
require coordinator replanning. See [worker questions and additional access](#worker-questions-and-additional-access).
Every answered worker question, with its question text, the user's verbatim
answer, ids, timestamps and answering session, is visible to later workers and
the reviewer through `list_sources`/`read_source` and the recovery capsule's
constraints (see [input history](../input-history-and-replay/index.md#answered-questions)).
Lost workers are retried only after their absence is confirmed, and an
uncertain action receipt prevents replay (a receipt settled with an observed
end, such as an owner stop, or that provably never launched, is not uncertain). A worker failure about the work is
retried at most twice. A lost worker, or one whose engine crashed or would not
start, falls under the [transient-failure retry window](../failures-and-cancellation/index.md#transient-engine-failures).
The delay before each retry grows to at most a minute, and retries stop only
after failures have kept repeating for 10 minutes. A worker whose route itself failed (an
engine-reported exhausted plan, rate limit or unavailable model, or an engine
that would not start or confirm the worker's mode) is instead retried on the
next available route, possibly another provider. Those retries don't count
against the two ordinary retries and are bounded separately. A routing refusal
stops the work under its own name and is never retried. See
[routing and fallback](../routing-and-fallback/index.md#automatic-worker-routing-unavailable-routes). Coordinator, worker and review turns have no runtime total
deadline; a stalled engine receives an adapter nudge rather than being killed. Their
backstops are the turn guard's tool-call ceiling and silence cut. Owner-decision,
dependency-decision, peer-coordination, shared-conflict and technical-recovery turns
have whole-turn budgets of 300 to 600 seconds from prompt delivery. Every turn shows
its budget, elapsed time, observed context against the session-continuation gate,
remaining retries and review repairs, and backstops in one `limits` section (see
[turn limits](../recovery-capsules/index.md#turn-limits-shown-to-the-model)). Scope reservations remain occupied until engine termination
is observed. A task waiting for another task's capacity remains pending with a
bounded wait. An accepted senior escalation or the coordinator's recorded choice
to consult during technical recovery can schedule a read-only consultant. The runtime builds that
consultant's packet from the reports the escalation names and the escalated revision's
reports; a plan that names the consultant is refused. Three accepted automatic replans for one
unresolved coordinator handoff since the latest user message or answer and the risk-specific
review cycle budget bound the respective loops; a changed handoff is new evidence, while an
exhausted limit requires user input. Any user message or completed question answer restores
the replan budget. Worker-local answers emit `WORKER_USER_ANSWER_RECEIVED` in the
answer transaction; a batch resets the budget only once all its answers are
recorded. Runtime access decisions never count as user input.

Materialized sprint coordinators can inspect their authenticated dependency
graph with `sprint_graph` and read a member's bounded durable outcome and
published reports with `sprint_task_result`. The runtime supplies direct
predecessor/dependent context at coordinator start and keeps these reads within
the current sprint. The coordinator reads and validates prerequisite evidence
before handing the worker verified facts and source references in its bound
objective or pointing it to project files within its assignment. A worker
objective that directly instructs a call to a coordinator-only sprint read is
refused before dispatch. Each card has its own execution. Assignment-level
`predecessor_reports` remain scoped to the work graph within one execution.
The report catalogue and report pages distinguish reports
bound by ID and digest to a completed assignment of the current plan revision
from earlier bindings and unbound publications. Reading through the last page
confirms the retained report content. The coordinator checks whether that
content delivers the inputs it needs. A checkout availability result covers
only paths with recorded file evidence. Queue readiness follows task
dispositions, including eligible owner decisions, independently of these
report and checkout observations.

### Coordination between tasks

A Workspace coordinator can use `peer_coordination` to discover current
executions in its project, narrow the list by sprint, and read a bounded
summary of a particular task's objective, blocker and active assignments.
It can send a question or information to that task and reply to a particular
message. The runtime binds the sender to its authenticated coordinator
channel and carries the source task, attempt and message ID into the recipient's
prompt. A reply refers to the original message ID. Repeating an identical
request on the same channel returns its recorded receipt.

Format 14 stores new peer message bodies in private per-message journals. The
runtime reads the selected bodies for an inbox page or recipient prompt.

The recipient can consider this context while its own work is in progress.
Owner decisions, permission requests and a manually paused task remain under
owner control. The worker's `shared_file_coordination` tool continues to
support its narrow questions about an exact reservation.

For a conflicting checkout reservation, the waiting coordinator can ask the
holder to yield. The holder may accept or decline. After acceptance the
scheduler waits for the holding assignment and its effects to settle before
admitting work on overlapping paths. It checks access again at admission.
Once the beneficiary releases the files, the holder's eligible work can
continue under the ordinary scheduler.

### Sprint impact checks after an owner change

When the owner changes a running sprint member (an owner message delivered to
its coordinator, an owner rework request, or an owner answer to a coordinator or
worker question) while other members are still unstarted drafts, the runtime
records `SPRINT_IMPACT_CHECK_REQUIRED` and refuses the task's completion with
`sprint_impact_pending` until its coordinator records a verdict. A worker's
replan or scope request is not such a change. The coordinator's next planning or
reconciling turn names the trigger; it reads the drafts with `sprint_graph`
`include: "pending_descriptions"` and calls the coordinator-only
`sprint_revision_submit` (`unchanged`, or `revise` with draft updates, new drafts
and cancellation proposals). The service validates a revision under the machine
lock against the live graph, then the runtime schedules a mandatory independent
fresh review (`_sprint_revision_review_N`, at most three reviewed revisions per
trigger before the owner decides) that never binds the task's own review,
verification or completion. An approved revision is applied by the runtime in an
Automatic sprint and waits for the owner's Apply or Reject in a Hybrid or Manual
sprint; cancellation proposals are only shown. Drafts a pending revision changes
do not start (`sprint_revision_pending`); Workspace shows them as **Waits for a sprint revision**
with Start off, from the revision itself even when the order was read before it, and the owner's
card shows each change as before and after with Apply and Reject. If a confirmed
draft version no longer matches an unapplied owner proposal, that proposal is
inapplicable and releases its holds. Started, finished or archived tasks
and the approved plan are never written. Details:
[re-checking the sprint after an owner change](../../cortex-workspace/local-task-execution.md#re-checking-the-sprint-after-an-owner-change).

## Timing diagnostics

The runtime records metadata-only startup, first-update and changing scheduler
wait observations. They do not alter dependency, scope, capacity, review or
release decisions. The former phase timeline reader was removed (see [removed readers](../observability/index.md#removed-python-era-readers)); missing historical evidence is not inferred.

## Typed sprint dependencies

A sprint plan can declare named outputs and the inputs that consume them. An
input names a direct predecessor and matches its declared name, version and
kind exactly. A plan with a missing declaration is refused before its drafts
are created. Existing dependencies without typed inputs retain their previous
settlement rules.

An execution worker publishes named evidence with its immutable report.
A Markdown output identifies the report itself. A JSON output carries a
complete object of up to 8 KiB alongside that report. The runtime checks the
publication receipt, the accepted worker result, the report bytes and the
current independent approval and verification. The independent reviewer
assesses whether the content satisfies the objective. The consumer's
coordinator can retrieve the exact declaration through `sprint_task_result`.

An evidence review finding can use an explicit `republish` array when collecting
observations also requires a corrected typed artifact. The named execution node
must already own every listed output. Cortex sends the exact observation back
to the execution node that produced the result. The original result and its
receipts remain available alongside the new evidence. Cortex schedules a
separate publisher for the explicitly requested typed replacements. That
publisher reads both reports and receives ownership only for the listed outputs.
The evidence continuation publishes observations under its own attempt identity.
A repair finding cannot use `republish`.

A reviewer who asks for a document repair need not repeat the typed output claim. A runtime-created review repair (`_fix_<cycle>_<producer>` scheduled by a recorded `REVIEW_CHANGES_REQUESTED`) that publishes exactly an output the plan still binds to its completed original producer, or to one of that producer's earlier repairs, receives that authority from this lineage when it calls `write_report`: the binding moves to the repair and `TYPED_OUTPUT_AUTHORITY_RESOLVED` records the source and the outputs, so the corrected report is the authoritative deliverable and no stale-publication review cycle follows. Any other claim keeps the `deliverable_output_wrong_node` refusal: an output bound to an unrelated node, an undeclared output, a sibling or evidence collector, a repair of another producer, and an output that another repair of the same producer still has open (a concurrent replacement). A replay finds the output already owned.

When a completed repair could not publish an output owned by its original producer, an independent review can identify the stale producer report as its sole blocking evidence finding. The runtime matches the report to the recorded ownership conflict and assigns a publisher for that exact output. The publisher reads the prior report and the completed repair report. Publication and result acceptance both check the selected prior report ID, digest and output identity. Waiting consumers resolve the new report after review and verification.

A refusal of a review repair's typed publication is raised to the coordinator immediately. When a runtime-created `_fix_` repair was refused an output (its lineage cannot be verified, or another node or open repair holds it) and still does not own it when it submits its result, the runtime does not accept the untyped copy as a completed repair that review would then find stale: it records the attempt as failed with an `other_role_work` blocker naming the output (the result report stays published) and raises `HANDOFF_COORDINATOR_REQUIRED` through the existing handoff. The coordinator's handoff answer for the output records `deliverable_output_requires_producer` and the task returns to planning with the exact outputs to bind, as before. The escalation is recorded once per assignment (a recorded `HANDOFF_COORDINATOR_FALLBACK` for it ends it), a repair whose authority later resolves is not escalated, and evidence collectors, siblings and unrelated claims keep the plain `deliverable_output_wrong_node` refusal.

### Test-first baseline nodes

A plan task may set the optional boolean `test_first_baseline` (additive; omitted means false; the advertised `plan_submit` and `steer_plan` task schema describes it). It marks a node that adds a regression and must show it failing before the source fix that a dependent node makes. The runtime adds a `test_first_baseline` object to that node's assignment: the guidance and the path of its assertion helper, `scripts/expect-failure.sh` (shipped in the runtime payload and resolved against the service's runtime root, so it also works in a project with no `scripts/` folder). The helper is `expect-failure.sh [--exit STATUS] --match TEXT [--match TEXT]... -- COMMAND [ARGS...]`: it runs the command, prints its complete output, and exits 0 only when the command failed (with `STATUS` exactly when given) and its output contains every `--match` text; it exits 1 when the command passed or failed differently, and 2 on a usage error such as no `--match`, so an unspecified failure never satisfies a baseline. The worker cites that helper run as the node's passed check. A raw nonzero run is still refused with `open_failed_check`, whose correction now names this helper. The source fix and the later passing regression remain separate dependent nodes with their own checks.

A typed prerequisite with missing, ambiguous, altered or stale evidence holds
the consumer. A manual close cannot supply this evidence. Reopening or
replanning the producer invalidates earlier evidence until the producer
publishes and clears the same review and verification gates again. A running
consumer keeps its original binding. Once the producer has repaired the
output, the consumer needs a fresh execution plan to adopt the new binding.

At a planning continuation, the coordinator can deliver an evidenced Direct answer for an eligible informational request or assign collection of missing observations. Recovery guidance asks the coordinator to check an earlier worker's prerequisites against current owner decisions and provider requirements. An unavailable verification sandbox is reported as an infrastructure failure.

For an ordinary task awaiting its first plan, the first coordinator turn that ends without recording a plan, answer or question gets one corrective continuation. If the second turn also ends without a result, the runtime requests a technical diagnosis from the same task's coordinator. A changed authenticated diagnosis renews planning while retaining the original outcomes and checks; it does not ask the owner to approve another attempt. Reconnecting to the conversation and automatic session replacement preserve the count. Runtime-owned checkout waits consume no model turns or planning budget.

During final reconciliation the coordinator submits its result through the synthesis tool. The native session withholds its ordinary draft chat text while keeping tool activity, owner questions and replies to active steering visible. The runtime publishes the accepted result once. Recorded check names retain their original wording, and the coordinator supplies the explanation in the selected chat language.

## Early execution dependencies

A worker can signal a dependency while it still has independent work to do.
The signal records completed work, what the worker needs, the evidence for the
blocker, how to verify the result and the exact next action. The coordinator
uses a scoped turn to link an existing execution step, reuse its published
result or add one producer through active-plan validation. The runtime binds
the decision to the exact wait and validates the combined graph, including
earlier dependency signals. The plan revision and the issued worker brief
stay in force.

When an execution worker requests a new decomposition through `scope_request`
while independent work is running or ready, Cortex checks the requested paths and records the
reason and paths in that worker's dependency checkpoint. The coordinator can
link or add the missing prerequisite without cancelling the sibling. Repeating
the same accepted request returns its recorded decision. With no independent
work left and no outstanding owner obstacle, the worker's scope proposal
enters ordinary recovery for replanning. An open owner decision, access action
or external wait keeps the proposal parked. Resolving the obstacle lets the
affected worker retry first.
Neither path grants additional write access.

Worker requests for a new plan or senior advice and review requests for
changed scope use the same checkpoint to let independent steps finish.
The scheduler keeps dependents blocked. Once independent work and command
effects settle, the runtime starts one replan with references to every
deferred request and any exhausted dependency checkpoints. The validated
consultation question stays attached to that request. A proposal that has
already reached the repeated-handoff limit stays refused. The technical
consultation for that limit also waits for independent work to finish.
The checkpoint itself
does not pass the review or complete the blocked step.

A worker that reaches the blocker can record a checkpoint. The runtime
reconciles command receipts and observes the worker process exit before
releasing the slot. This lets the producer run even with a one-worker limit.
The parked node can resume when the producer's accepted result is available
and its checkout effects are settled. The runtime delivers the result to a
healthy live session or restores the checkpoint in a fresh attempt of the same
node. The worker receives the exact producer report reference and the retained
verification criteria. The restored worker can page the complete command outputs
referenced by its checkpoint using `read_large_output`. The brief labels the
checkpoint's `command_receipts` as historical context and states their eligibility
in `command_receipts_eligibility`: `result_submit` verifies a check only with a
receipt from a command the current attempt ran, so a check the worker reports as
verified is run once in the new attempt; cited as is, an earlier receipt is
recorded unverified with `evidence_gap: foreign_attempt`. A restored isolated checkout keeps the observed
checkpoint. Scoped producer file reads verify canonical content before
returning it to the worker.

An outstanding dependency signal blocks parking for an external job. A worker
that parks for an external job can reclaim its isolated checkout after the
runtime observes the job. A tracked status file may change only when the
complete bounded observation matches that file in the checkout. The index,
mode and unrelated inputs must still match. Clipped observations and older
checkpoints require an exact match. A cancelled watch retains its checkout
lineage for settlement.

When a plan changes, reuse follows both declared and dynamically linked
dependencies. A retained producer's required report is bound to the original
completion and the new reader's attempt. An added worker waits for the same
mandatory diagnostic step as the original workers.

Idempotent requests record the signal, checkpoint and decision transactionally.
A missing decision keeps the node parked. After an unresolved decision turn,
the runtime admits one scoped coordinator repair for the same plan, graph and
owner input. It can reuse a producer or add a step that verifies the missing
prerequisite. The repair uses the existing checkpoint and dependencies, so
independent work can continue. A decision launch that never started its engine
session is started again once its process has settled. Each decision turn has a
10-minute budget from prompt delivery, shown to the coordinator in the turn's
`limits` section, which also marks the repair turn as `last_decision_turn`. After
two turns on one snapshot end without a decision, the runtime returns the task to
its coordinator for a replan with the checkpoint (`dependency_no_progress`, see
[dead ends](../task-lifecycle/index.md#dead-ends-never-loop)). When that replan
has already been used for the node or the return budget runs out, the runtime
routes the checkpoint and unfinished work for a delivery decision after the
other activity settles. A new owner message or a changed
graph lets the runtime reconsider the dependency. Earlier parked checkpoints
with a recorded unresolved decision are eligible for the same repair.
A failed producer follows the existing recovery path.

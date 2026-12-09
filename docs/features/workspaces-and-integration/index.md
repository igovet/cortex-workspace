# Project scope and filesystem effects

Linked worktrees share the logical project's [private home store](../../project/storage.md#where-the-database-lives-and-how-it-moves) for their channel.

> Project binding and integration below are grounded in the Rust source. Detailed claims about host behavior still need independent verification where no source or recorded observation is cited.


Worker changes normally target the canonical project root for incoming ACP or project-folder execution. The Workspace service can also select an [assignment-level worktree](#assignment-level-worktree-custody) for eligible work. In Workspace's [separate worktree mode](../../cortex-workspace/local-task-execution.md#separate-worktrees), they target the verified linked checkout instead. File and command evidence cannot cross checkout roots, even when the file bytes match.
The runtime owns checkout provisioning and integration. Workspace can dispatch
a writer in its own linked checkout while another task's
independent review reserves the project folder. The runtime requires disjoint,
literal scopes on existing files, a clean committed project checkout, a supported
engine route and retained duration estimates. The predicted overlap must exceed
the conservative checkout cost derived from observed worktree provisioning and
completed worktree verification. Small nodes and cases without enough evidence
use the selected execution checkout when its reservation allows.

Two dependency-ready writers in the same Workspace task can use separate
assignment worktrees when their literal scopes share tracked text files and
the host can provide both checkouts. Timing history is optional for this decision.
Each worker sees the shared paths and receives guidance to make precise edits. The project gateway requires targeted edits on those paths.
The host checks that the committed checkout and its installed Git support the
merge before provisioning. When isolation is unavailable, one worker keeps write
authority for each shared file. Its peer can edit its other assigned files and
send precise proposals for the shared paths to their writer.

Automatic and Hybrid sprints can start independent ready members together in the
project folder or a shared sprint worktree.
The runtime binds the admitted executions to their sprint, the exact draft
roster and, when available, the clean local target branch and commit. Eligible
writers use their own assignment worktrees against that common base. The
selected checkout receives the combined changes before independent review and
verification. Each transfer checks the selected branch and base commit and
matches the destination's patch digest to the last recorded integration for
that sprint batch. An unexpected destination edit leaves the files in both
checkouts intact. Commits that include other members’ edits to these files wait
for those members’ current verified results to be accepted. Without an isolated
route, read-only work can continue while writers use the shared destination in
queue order.

The assignment worktree journal stays in the logical project's existing channel
store. It
records an intent before Git provisioning and retains the verified checkout
identity. Its bounded integration operation applies modifications of tracked
regular files to the selected destination only after the engine exit is confirmed.
It rechecks the write scope, target state and file leases, and records success
only after reading back the resulting files. For an overlapping file, it merges the
common base, the target version from the task's recorded integration history and
the later worker's version. A merge conflict or unexpected target version leaves
both versions in their checkouts. For a confirmed text conflict, the coordinator
requests one resolver for the exact conflict. That worker can read the preserved
base, target and incoming versions and submit the resolved text for the affected
paths. Larger resolutions can be submitted as contiguous UTF-8 pages and sealed
after every affected file is complete. The runtime checks the original inputs
again and applies the resolution
after confirming the resolver exited. Unresolved effects block dependents, review,
verification and completion. Final review and verification run on the canonical
checkout with the integrated changes. The runtime records provisioning,
integration and successful verification durations for future scheduling.

An isolated execution step can park at a dependency checkpoint. After the
runtime observes the worker process exit and settles its effects, it records a
digest of the supported tracked changes. The next assignment for that exact
step and revision reuses the same checkout only when the recorded Git identity,
index and patch still match. A changed checkout or unconfirmed process exit
keeps the work parked for reconciliation. The worker can use the producer's
published report and read bounded canonical text through
`dependency_result_read` when the current bytes match the exact producer's
integrated file or recorded gateway write. The original checkout keeps its local
bytes. A missing file digest, inaccessible path or changed canonical file is
reported as unavailable, and a dependency read grants no write coverage.
Final integration accepts intervening canonical writes when they match
the linked producer's gateway receipts. Unattributed canonical changes
leave both checkouts available for reconciliation.

In Workspace, [closing a sprint](../../cortex-workspace/local-task-execution.md#editing-saved-tasks-and-closing-sprints) archives the sprint and its tasks without changing checkout files or branches. Incomplete started work, disputed completion and an ongoing merge or pull-request operation block closure. Drafts can be archived without starting, and existing purge safeguards still protect unmerged work.

The manual **New task** control in a sprint first saves the draft, then links that same task to the
sprint. If the link is not confirmed, refresh the project and check the saved
draft before retrying. Replaying the same create request returns the same draft;
linking its existing membership again does not add a duplicate. Linking has
four machine-wide slots separate from general machine actions; it still requires
the machine-state lock and a valid sprint and task. Draft creation and active
model/effort settings use [reserved writer capacity](../../project/storage.md#storage-and-recovery)
without changing the order of accepted writer work. Live model and effort
choices take effect at the next use, not in a prompt already in progress.
An [owner-approved agent proposal](../../cortex-workspace/local-task-execution.md#agent-proposals-for-saved-tasks)
to add a sprint member saves the draft and its roster entry together. If the
service stops during publication, the retained receipt selects either both
changes or neither.

The runtime reserves dependency-ready scopes and starts workers as host memory
and connection capacity allow. Nodes over a configured per-task ceiling remain
pending. A connection's `max_concurrent_sessions` setting ranges from 1 through
64. Coordinators never take a worker slot. One writer holds an overlapping
scope on each checkout. When a project-change review has a complete authoritative path
binding, its lease covers those literal checkout-relative paths from review
admission through verdict; disjoint writers may proceed, while overlapping
workers and owner Code edits wait. Incomplete attribution, unsafe or excessive
path sets, observed unresolved effects and legacy review bindings keep the
checkout-root lease. Runtime verification and reconciliation retain full-checkout
holds, since host commands can read the whole project.
Verification that runs host commands needs a stable checkout even without
recorded changes. Sprint plan reviews, sprint revision reviews and reviews with
no project changes to certify do not wait for writers or take a new reservation.
A sprint revision review preserves an existing reservation if the task's current
revision has already passed host verification. Writers in separate worktrees can proceed. External digest drift during verification starts fresh independent review within the review-cycle limit. Each observed command output remains in the original run. A finished worker keeps its session slot until its
engine is confirmed gone and the reservation is released or safely reclaimed.
A finished, failed or cancelled worker's write scope is likewise held until
its engine's reservation is released on a confirmed exit (or every delegation
row of its attempt is terminated with no reservation left unreleased). A node
of a finished (completed, cancelled or failed) task, or of a task being
deleted, holds no files at all, whatever rows its attempt left: its channels
are revoked and its nodes never run again. Rows written by earlier builds are
read the same way (`holdings_tx` in `crates/cortex-core/src/scheduler/policy.rs`),
so a dead worker of an abandoned task never blocks new work. A dependency-ready
writing step whose files another unfinished task's worker still holds waits
for that holding, with one `NATIVE_WRITE_CONFLICT_WAITING` record naming the
holder task, the step and the overlapping paths
(`crates/workspace-service/src/native_runtime.rs`), instead of stopping its task
with `native_continuation_unavailable`. The same holds for a step queued behind
another task's open access request. While it waits, the Working card and opened
task read "Waiting for the task “<title>” to release <files>" (projection warning
`waiting_for_files`), using the title shown on the holder's card when available.
The step starts by itself once the holding ends; the owner is not asked. A stop that does name `native_continuation_unavailable`
says, from the scheduler's own rules (`claim_obstacles_tx`), which step could
not start and why: the files and the owner's `deny-write:` rule that denies
them, an earlier step of the same task whose engine exit was not confirmed, the
task holding the files, a retry pause, or that no reason was recorded.
Terminal task and unexpected prompt-error cleanup also stop owned engines
without requiring manual stop. Partial-launch writer locks remain held through
shutdown and stay quarantined when exit cannot be confirmed; a leader exit alone
does not release a group with active children. See
[cleanup boundaries](../failures-and-cancellation/index.md#terminal-resource-cleanup).


### Waiting for another task

A coordinator can register its own wait for an exact task in the same project
when a handed owner instruction requests it. It selects the completed state
or any terminal state. Verification and acceptance keep their own evidence. The runtime keeps the target identity and observes a
qualifying result after restart, even if the target has since reopened. New
work waits while existing workers may finish. An owner instruction can cancel
the exact wait, and an independent manual pause stays in effect.

Peer context shows this task wait separately from ongoing external operations.
An unavailable target does not count as complete. Reciprocal or transitive
waits are refused before changing the queue.

### Cooperative checkout yield

A coordinator can offer a checkout yield to the coordinator whose running
writer blocks a dependency-ready writer in the same project and checkout.
The offer binds the current plans, overlapping scope and exact holder
assignment. The holder can accept the earliest valid offer, or decline it.
The requester can withdraw before transfer. Cortex sends each decision as
a distinct coordination message.

Accepting queues a checkpoint. The current writer keeps its reservation
until its result is recorded, the host confirms process exit and commands
are settled. Then only the selected pending writer can take the contested
reservation, through normal policy. Cortex resumes the yielded execution
after that writer releases its reservation. An owner action supersedes
the cooperative pause, and ordinary checkout protections still apply.
Pending offers expire without stopping a worker. Active review and
verification cannot be yielded.

All project operations by Cortex MCP tools use the authenticated runtime gateway.
For a project-relative `project_read`, the caller supplies the direct path from
the bound checkout before dispatch, both individually and in a batch. For
example, if `episode/preparation/plan.md` names the verified sibling
`../narration/readme.md`, pass `episode/narration/readme.md`, not
`episode/preparation/../narration/readme.md`. Establish the reference's base
and target from source or an authorized directory listing; do not guess, cross
symlinks, escape the checkout, or rewrite an access refusal. A project-relative
request with parent segments is rejected, not normalized by the gateway.
Native-tool disabling is engine-specific, not a uniform guarantee: Claude's native
`Bash`/`Read`/`Edit`/`Write`/`Grep`/`Glob`/`NotebookEdit` are refused through
`disallowedTools` (see [claude-engine](../claude-engine/index.md)), so its project
reads and writes stay fully observable through the gateway. Codex disables native
`shell_tool`, but native `apply_patch` remains available, and the installed Codex
CLI exposes no supported switch to turn off `unified_exec` either; both stay native actions, visible
only through partial ACP tool-call events rather than the gateway (see
[codex-engine](../codex-engine/index.md)'s current runtime gateway policy).
Coordinator, consultant and review roles are read-only; other
workers may write only within their assigned scopes. File replacement checks an
expected hash or absence and rejects private paths and symlinks. A hard-linked regular file inside the project reads normally and a write replaces its directory entry atomically without touching the shared inode. `project_write` also takes `encoding: "base64"` for binary content (decoded size at most 750000 bytes); command `changed_paths` are attributed project writes too, and `project_edit` treats an unchanged result as success and applies when the old text still matches uniquely.
Direct private/Git/denied-path overlays are not a guarantee against arbitrary host
code, outside aliases or Docker. A project digest does not cover outside resources.
Auto grants writing workers full host execution. Development and Guarded use the broker's Landlock rules for writes. Reviewer and verification commands run with restricted writes. Verification can write to eligible existing Git-ignored directories. Ordinary owner-readable host files remain readable during verification, including when a project is rooted at `HOME`; Cortex stores and recognised credential paths stay hidden. Command environments filter Cortex/credential variables but
use owner toolchains, validated SSH-agent access and shared network. `command_run`
defaults to 1800 seconds (30 minutes; `timeout_seconds` sets more); outside commands
default to 600 seconds. On a timeout, stop or authority loss the command and every
process it started are stopped, including a child in its own process group (Playwright's
detached `webServer` once kept its port after a timed-out run). A command's stdin is
`/dev/null`: a killed Node child once left the shared MCP-server stdin non-blocking and
every later Cortex call of that worker failed with "Transport closed" (2026-10-22). Declared scope is coordination, not the writing worker's whole-project
OS grant. See [access modes and limitations](../permissions-and-containment/index.md#access-mode-development-guarded-and-auto). Ambiguous effects retain
an unresolved receipt and cannot be replayed as though nothing happened.

External editors can still change project files. Review binds the complete observed
project digest from dispatch to verdict, verification and completion. Drift blocks
acceptance; a digest does not prove which OS process authored a change. Unsaved
editor buffers are not inferred from an absent client capability.

Project snapshots bind review and verification to the current checkout. See the [Core workspace implementation](../../../crates/cortex-core/src/workspace.rs) for path handling and revision capture.

Fixed read-only Git status/diff commands provide retained review context, with
external diff, text conversion, hooks and fsmonitor disabled. The diff includes
pre-existing edits and is not an authorship claim. Model commands cannot read `.git`.

## Code lease and managed file effects

A local desktop Code lease prevents overlapping writes through this project's
structured file tools (`project_write`, `project_edit`, `project_delete`,
`project_mkdir` and `project_skill_link`) in the same channel. A conflicting
effect is refused before mutation with `owner_file_lease_held`. The scheduler
waits with that reason when managed writer admission overlaps an active owner
lease. Disjoint file-scoped work need not wait. Code saves validate the lease
and disk revision. This does not constrain host commands, outside writes from
other projects, native engine writes, Git or external editors and terminals.
See [Code editing and write leases](../../cortex-workspace/ide-and-git.md#code-editing-and-write-leases).


## Integration

Workspace owner actions operate on the registered checkout or the verified task worktree. The service implements merge, squash and pull-request actions with retained admission and outcome evidence. See [separate worktrees](../../cortex-workspace/local-task-execution.md#separate-worktrees), [IDE and Git](../../cortex-workspace/ide-and-git.md) and [service integration handlers](../../../crates/workspace-service/src/machine/integration.rs).

### Assignment-level worktree custody

The Workspace service can provision a linked checkout for a writing assignment that would otherwise wait behind another task's active review of the canonical checkout. The scopes must be disjoint. Selection uses retained worker and reviewer durations and a conservative cost from matching checkout preparation and verification measurements. The project must have a clean committed checkout, and the selected scope must consist of bounded literal tracked files. Missing timing or unsupported host or engine evidence leaves the ordinary shared-checkout wait in force.

The service records the intent before Git runs and binds the observed checkout to the exact assignment, plan revision and owner epoch. The worker uses that checkout for scoped effects. After a completed assignment, the runtime validates and transfers its bounded patch under the repository and destination write fences. It checks scope, base and destination evidence before applying. Both the initial execution pass and the live refill pass settle eligible worktrees and use the same assignment selection policy. Once a patch lands, its dependents can start in a free slot while independent workers continue. Conflicts or uncertain effects retain the checkout and custody record, prevent automatic replay, and block completion. Task-level worktree controls remain separate. See [Core selection and integration](../../../crates/cortex-core/src/workspace_worktrees/assignments.rs) and the [service launch and settlement](../../../crates/workspace-service/src/machine.rs).

When planning independent package qualification, give the build step the paths it actually modifies. Separate archive-only checks from source changes so they can run without claiming write access to the checkout.

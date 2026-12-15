# Project scope and filesystem effects

Linked worktrees share the logical project's [private home store](../../project/storage.md#where-the-database-lives-and-how-it-moves) for their channel.

> Project binding and integration below are grounded in the Rust source. Detailed claims about host behavior still need independent verification where no source or recorded observation is cited.


Worker changes normally target the canonical project root for project-folder execution. The Workspace service can also select an [assignment-level worktree](#assignment-level-worktree-custody) for eligible work. In Workspace's [separate worktree mode](../../cortex-workspace/local-task-execution.md#separate-worktrees), they target the verified linked checkout instead. File and command evidence cannot cross checkout roots, even when the file bytes match.
The runtime owns checkout provisioning and integration. An independent Workspace
writer can start in a linked checkout while another task holds the canonical
checkout for review or verification. Supported Git projects can isolate writes
scoped to files, directories, new paths, and wildcard patterns. The runtime
copies supported dirty project files from the observed checkout, including
files outside the declared write scope that the worker may need to read. The
number and aggregate size of dirty input files do not determine scheduling
eligibility. Ordinary integration checks the affected paths and preserves
unrelated canonical edits and index entries. It can proceed alongside a writer
whose reserved paths are disjoint, subject to the checkout's review and
verification holds.
During execution, a required older checkout can contribute compatible text edits through a three-way merge. For overlapping edits the current coordinator can assign a merge worker. An existing technical question about the same transfer can be reconsidered after an update when the retained evidence identifies the three file versions.

Historical measurements still inform checkout costs and scheduling order.

Eligible independent tasks can edit the same file from separate assignment
worktrees. Integration compares each candidate with its retained base and the
current destination. Compatible text changes are combined. An overlapping
change that cannot be merged retains the candidate and the destination for
resolution.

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

A task that writes in the shared project folder is judged by its own write set,
never by the whole tree. Changes to other paths (another task's or the owner's
uncommitted work) neither invalidate its review and verification binding nor
block Automatic finish. Automatic finish and Commit stage and commit only the
task's own pending paths (an exact-path commit) and leave every other change in
the tree untouched; the finished task's integration record keeps the foreign
paths it left uncommitted (`toleratedForeignPaths`: exact count, at most 50
names). A change to one of the task's own recorded files, an unreadable state
or a failed listing still blocks with `workspace_drift`, and the reason names
which of the task's files someone else changed. This applies to Manual
Commit as well; it is not specific to Automatic.

The task's own paths come from the paths each of its commands and writing turns
changed between a dirty-file listing before and after it (tracked and untracked
files, never Git-ignored build output such as `target/` or `node_modules/`), plus
its write receipts. A path another task changed during the same window cannot be
told apart and stays bound to the command (an overlap invalidates; paths outside
the window never do). Up to 20,000 paths bind individually. The review binds the
whole checkout only when a record is genuinely unknown: a command recovered
after a restart without its listing (`outcome_unknown`,
`settled_without_listing`), a writing turn that ended without a reply while its
engine was still alive (`turn_outcome_unknown`; a turn whose engine process had
exited is complete), a failed or nested-checkout listing, or more than 20,000
changed paths. A review invalidated by drift records on
`VERIFICATION_REVISION_CHANGED` what it bound (`binding`) and a plain-language
`why`.
The runtime binds the admitted executions to their sprint, the exact draft
roster and, when available, the clean local target branch and commit. Eligible
writers use their own assignment worktrees against that common base. The
selected checkout receives the combined changes before independent review and
verification. Each transfer checks the selected branch and base commit and
matches the destination's patch digest to the last recorded integration for
that sprint batch. An unexpected destination edit leaves the files in both
checkouts intact. Commits that include other members’ edits to these files wait
for those members’ current verified results to be accepted. When a clean common base is unavailable, an eligible first member can prepare in isolation under an independent review hold. Later members can start in an
assignment worktree containing the recorded dirty inputs. Its changes reach
the exact recorded destination when earlier unresolved scopes are disjoint and
the destination's review, verification and writer holds allow it. An opaque
unsettled command or unknown checkout effect keeps the hold. Cortex checks
the branch, preserves prior unrelated edits and combines nonoverlapping text
edits when it can verify the earlier write. Explicitly assigned ignored
evidence paths can carry bounded binary artifacts, such as screenshots. When
isolation is unsupported, read-only work can continue while canonical writes
take turns. When sprint members were admitted without a clean shared base,
eligible independent writers can capture the current working files and start
in private worktrees. Their integrations follow the recorded batch order.
Workspace identifies the preceding sprint member when an operation waits for
its turn. It lists paths for an observed file conflict.

The assignment worktree journal stays in the logical project's existing channel
store. It
records an intent before Git provisioning and retains the verified checkout
identity. Its bounded integration operation applies supported regular-file
changes to the selected destination only after the engine exit is confirmed.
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
verification and completion. Review and verification bind to the integrated
state of the intended checkout. On a supported Git checkout, an independent
reviewer with an exact, nonempty file lease gets a verified read-only snapshot
on the first claim, even before a second writer starts. An active canonical
writer can also trigger a snapshot for a wider review. The
runtime rechecks the review input before accepting the canonical result.
Before provisioning a new copy, Cortex checks recorded write paths, command
changes and review dependencies against the copy’s scope. For an ignored input
outside that scope, Cortex can copy the exact regular file when the reviewer
has read access and the latest worker write and successful request agree on
the path and SHA-256. A missing receipt or insufficient access defers the copy
(`review_worktree_ignored_input_outside_scope`). Different bytes trigger
`review_worktree_ignored_input_changed`. The review then rejoins the queue
for the canonical checkout. The runtime checks the copied files and their
modes against the journal and rechecks the originals before binding.
Whole-checkout review still requires the complete inventory to match.
When a private review copy is rejected, its deferral names the failed observation,
binding, head, inventory or bound-path guard. The fallback to live review
checks the exact nonempty lease when available and can proceed alongside a
writer on disjoint paths. When that lease is unavailable, the fallback waits
for canonical writers. The admission recheck can release the wait without a
new plan, owner answer or spent review attempt. The original comparison guards
still apply. Inventory and
bound-path deferrals include aggregate difference counts. After external
drift exhausts the live review budget, one more capture can run when a
recorded writer has released the checkout or a later live review has become
unstable. Selection consumes the retry and records which input changed.
The private input preserves the visible empty-directory inventory, including
removal of empty clone directories left by deleted tracked files. The retained
source digest binds that inventory. A later unrecorded directory change keeps
the private copy in custody instead of allowing cleanup or acceptance.
If the source changes during capture, a single fresh attempt is available
while the canonical writer still holds the checkout.
[Shared offline verification](../../project/shared-verification.md) describes
the separate sealed container route. The runtime records provisioning,
integration and successful verification durations for future scheduling.

Before a recovery plan becomes ready or a sprint revision review is scheduled,
Cortex checks for unresolved assignment worktrees. It retains the affected
assignment references and the observed failure category. The runtime then
decides each copy itself and the plan is judged without waiting for the owner
(see [retained checkout decisions](#retained-checkout-decisions)). Cortex never
asks the owner about a copy; in particular a copy that holds no work of the task
is settled as follows:

- A copy whose commits and changed files are all already in the project's
  HEAD or checkout is discarded by the runtime (`ASSIGNMENT_WORKTREE_DISCARD_DECIDED`
  with `decided_by: runtime`, then `ASSIGNMENT_WORKTREE_AUTO_DISPOSED`). The
  cleanup pass then removes it.
- A copy provisioned from a checkout with uncommitted work starts with that
  work copied in. Provisioning records each seeded path and its content
  fingerprint in the copy's baseline journal. When the copy has no commit above
  its base and every file still matches that journal, it holds only the seed.
  This covers the same paths and content, with nothing added, changed or
  restored, and no ignored output other than seeded or reproducible output. The
  seed is someone else's in-progress work, so the runtime retires the copy
  without a question, even when the checkout has since changed. The event is
  `ASSIGNMENT_WORKTREE_RETIRED` with `reason: runtime_retained_seeded_checkout`,
  `closed_by: runtime`, `seeded_files` and a `seed_digest` of the journal. The
  folder and branch are left in place. The cleanup pass removes them only
  after the task is over and its own unchanged proof passes. This applies
  only while nothing was accepted from the assignment and no process works
  inside the copy. Any difference from the seed counts as work; such a copy is
  kept separately by the runtime.

When the runtime settles every unresolved copy this way, the plan is judged
in the same submission instead of being held.

A cancelled assignment whose checkout was rebound at a dependency checkpoint
uses the same exact runtime lineage as an original binding. Its unaccepted
changes are kept separately, so a cleared assignment reference does not leave
that copy blocking later plans. Completed copies waiting for transfer keep
their transfer requirement.
Both ordinary retry records and dependency-checkpoint records bind the exact
relinquished assignment. A dependency record using its direct assignment field
is eligible only with the recorded dependency-checkpoint reason and matching
creation, binding, node and revision; ambiguous identities remain unresolved.

When a submission still has to wait for runtime-owned copy settlement,
`PLAN_SUBMISSION_HELD` records the affected copies, task revision and owner
epoch. The driver rechecks the normal disposition route without another model
turn. This wait consumes neither the coordinator continuation budget nor the
post-consultation plan budget. Once the wait settles,
`PLAN_SUBMISSION_WAIT_SETTLED` lets ordinary planning resume with a fresh
continuation budget. A changed owner, revision or non-planning task state cannot
reuse the old wait. A specific owner decision, when required by existing custody
rules, keeps its normal question route. If a recheck discovers lost accepted work,
the settlement retains the refused submission and lost-work details in the fresh
coordinator capsule; ending the wait supplies no completion credit.

A recorded assignment copy that the runtime can no longer reach is settled by
the runtime before it judges the next plan; the owner is never asked to repair
the record, and the coordinator is told not to. With no live worker in it:

- A copy whose folder is gone and that held no accepted result, or whose
  creation never completed, is closed (`ASSIGNMENT_WORKTREE_RETIRED`,
  `closed_by: runtime`, with `CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME`). The
  cleanup pass does the same for every task. A folder whose parent is gone too
  counts as gone once the project's Git directory no longer registers the copy.
- A copy whose folder is gone after its result was accepted but before that
  result was integrated is closed, and the loss is recorded
  (`ASSIGNMENT_WORKTREE_WORK_LOST`). The plan is held once with
  `reason: assignment_work_lost` and the affected nodes, so the coordinator
  plans that work again; the next submission proceeds.
- A copy whose folder is still present but whose Git registration was removed
  is closed and its folder is left in place; the cleanup pass never removes it,
  because it cannot prove the folder unchanged.

A branch such a copy left behind is never deleted while it holds commits. A
copy whose integration began stays with integration recovery. A copy whose
parent folder is missing (for example an unmounted volume) is not judged
removed: the plan is held with a message that the runtime keeps the record and
checks it again on every submission, never refused with a code that tells the
model to have the owner repair it. Every plan hold for unsettled copies says
what the runtime does with them and what the coordinator does meanwhile. See
[missing assignment copies](../../../crates/cortex-core/src/workspace_worktrees/assignments/missing.rs).

An isolated execution step can park at a dependency checkpoint. After the
runtime observes the worker process exit and settles its effects, it records a
digest of the Git-visible regular-file contents, explicitly scoped ignored
files and staged index. This checkpoint can preserve large files, renames and
deletions before integration. The next assignment for that exact step and
revision reuses the same checkout only when the recorded Git identity, index
and contents still match. Existing checkpoints retain their original
comparison. A changed checkout or unconfirmed process exit keeps the work
parked for reconciliation. The worker can use the producer's
published report and read bounded canonical text through
`dependency_result_read` when the current bytes match the exact producer's
integrated file or recorded gateway write. The original checkout keeps its local
bytes. A missing file digest, inaccessible path or changed canonical file is
reported as unavailable, and a dependency read grants no write coverage.
Final integration accepts intervening canonical writes when they match
the linked producer's gateway receipts. Unexpected changes to an affected canonical file
leave both checkouts available for reconciliation. The ordinary route compares
only its affected paths during transfer, preserving unrelated staged and
unstaged changes.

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
binding, its lease covers those literal checkout-relative paths and observed
input dependencies from admission through verdict. Disjoint writers may
proceed, while overlapping workers and owner Code edits wait. When the exact
lease is unavailable, the runtime can fall back to effective execution scopes
or the checkout root. An unresolved effect still requires reconciliation.
Runtime verification and reconciliation retain full-checkout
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
defaults to 1200 seconds (20 minutes; `timeout_seconds` sets more, and a rerouted
`command_run` keeps that default); outside commands default to 600 seconds. A run
stopped at its limit settles with `failure: timeout`, a `timeout` object
(`limit_seconds`, `default`) and a message naming the limit. Runtime verification and
external-job waits keep their own deadlines. An exact rerun of a passing test or check
(same argv and cwd, on the same worker channel) while the project digest its receipt
recorded is still current, and whose run recorded no changed project path, returns that
receipt with `reused: true` and `reused_from` instead of running again
(`NATIVE_COMMAND_REUSED`); only known test, lint, type-check and format-check
invocations qualify, and a later failing run of the same command ends the reuse. On a timeout, stop or authority loss the command and every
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

Workspace owner actions operate on the registered checkout or the verified task worktree. The service implements merge, squash and pull-request actions with retained admission and outcome evidence. Acceptance of a task in its own worktree commits exactly the accepted content on the task branch; see [accepted results in a separate worktree](../../cortex-workspace/local-task-execution.md#accepted-results-in-a-separate-worktree). When the target moved on, Finish brings it into the task branch first and the runtime obtains a fresh result (the coordinator resolves conflicts and asks the owner only for product decisions), then accepts it under the owner's armed Finish confirmation and squashes it when it passed review and verification and holds nothing beyond the update; an owner Git action waits for a background fetch instead of being refused. A squash into a target checkout that another task is still writing runs at once beside it when none of the squash's files is one that task holds or has uncommitted (its own files stay untouched), and otherwise waits as a recorded confirmation and runs by itself when those files are released. An owner Update from target that stops at conflicts is handed to the coordinator the same way, and the Workspace says Cortex is resolving them with nothing needed from the owner. See [separate worktrees](../../cortex-workspace/local-task-execution.md#separate-worktrees), [IDE and Git](../../cortex-workspace/ide-and-git.md) and [service integration handlers](../../../crates/workspace-service/src/machine/integration.rs).

### Assignment-level worktree custody

The Workspace service can provision a linked checkout for an eligible writer
that would otherwise wait behind review, verification, or another writer in the
shared checkout. Ordinary isolation works with a supported committed Git base
and observes supported working changes. Scope matching uses case-sensitive
paths, descendant directories, single-component `*` and `?`, and a full-component
`**` for zero or more components. Brackets remain literal. An unsupported
checkout or engine route uses the applicable shared-checkout admission rules.

The service records the intent before Git runs and binds the observed checkout
to the exact assignment, plan revision and owner epoch. After the worker exits,
the runtime checks its scope, the retained base, and the destination under the
repository and destination write fences.

The ordinary route transfers scoped regular-file additions, edits and removals
together. A rename is a removal at the old path and an addition at the new
path. Both paths must be authorized. A file is removed only if the destination
still matches its retained original. If an independent change altered that file,
Cortex leaves the destination and the isolated checkout intact and records the
conflict. After applying the patch, it checks the index entries, removed paths,
and the bytes and Git executable flag of resulting files.

A path whose destination already holds exactly the copy's version (the same
bytes and executable flag, or already absent for a removal), tracked or a
declared ignored output, for example evidence copied there earlier, is no
conflict and is not transferred again. The other paths transfer normally. When
every path is already present the transfer changes nothing and the copy is
recorded as integrated and retired like any other; `ASSIGNMENT_WORKTREE_INTEGRATING`
and `ASSIGNMENT_WORKTREE_INTEGRATED` list such paths as `already_present`.

The destination branch may advance while a copy works, for example when the
owner or another task commits to it. The copy still transfers when the
destination has the same branch checked out and its tip descends from the
copy's base; the integration records that tip as `target_head`. A commit that
changed other files is no conflict. When a commit changed a transferred file
and the destination file is exactly that committed version, Cortex rebases
the copy's edit onto it with a three-way merge of the retained original, the
committed version and the copy's version. A clean merge applies; an overlapping
edit is recorded as a text conflict (`ASSIGNMENT_WORKTREE_CONFLICT`) for the
resolver described above. A switched branch, a tip that does not descend from
the base, an uncommitted edit of unknown origin and a removal of a changed file
remain refusals that leave both checkouts intact.

A refusal concerns only that copy. While another worker of the task is live,
the copy waits bound and records `ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED`
(`reason`, `waiting_for`) instead of stopping the task; see
[failures and cancellation](../failures-and-cancellation/index.md#recovery-cancels-only-live-assignments).
A live worker is one whose slot is still reserved and whose node is still
running in the current plan revision. A failed, completed, cancelled or replaced
node is never waited for, even while its slot waits for observed process exit.

A transfer that only waits for a busy destination (the repository lock, an
earlier task of the same sprint batch whose pending or running work may touch
the same paths, or another task's writer or review) also stays bound and records
`ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED` with `reason`
`assignment_worktree_target_busy`, its live siblings in `waiting_for` and the
unreleased earlier sprint tasks in `destination_holders`, once per distinct
cause. That wait holds only the copy's dependents: a failed node of the same
task still takes its failure route at once (see
[failures and cancellation](../failures-and-cancellation/index.md#recovery-cancels-only-live-assignments)).

A copy with an ordinary baseline is admitted file by file. A changed file waits
only while someone may still write it: an earlier sprint task whose pending or
running node scope, or unintegrated copy, covers it; another writer's held
scope; an overlapping review or verification reservation; another integration
of that file; or an owner file lease. A running host command of an earlier
sprint task holds nothing beyond its node's scope. Files nobody holds transfer
at once through the same before/after-verified effect and record
`ASSIGNMENT_WORKTREE_PARTIALLY_INTEGRATED` (the transferred `paths`, their
`path_hashes` and fingerprints); the copy stays bound and untouched destination
files stay intact. A free file that would need a three-way merge waits for the
complete transfer. The deferral then names exactly what waits:
`waiting_on` lists each holder (`holder_task`, or `owner` for an owner file
lease) with its files, and `destination_holders` lists those holder tasks. A
later pass finds the transferred files already present and moves only the rest.
The driver retries the transfer on every release it is woken for (a worker
exit, a capacity change, an owner action) and otherwise every second, so a
released file lands on the next pass. While a named holder is still active,
the scheduling watchdog treats the copy as waiting (`integration_wait`) and
does not wake or restart the driver. The Rust projection supplies the fallback
message "Waiting for «holder title» to finish writing N files". The web task
card uses the structured holder and file count to show "Waiting for «holder
title» to release access to N files". A reservation on a parent directory can
delay the transfer even when the holder never edits the listed files.

When the task then returns to planning, a copy whose accepted result waits only
for such a busy destination is no checkout question. The plan check records
`ASSIGNMENT_WORKTREE_TRANSFER_KEPT` (`decided_by: runtime`,
`outcome: transfer_required`, the `destination_holders` and the deferral it
answers), lets the plan be judged and keeps the copy bound across the new plan
revision. Work that depends on the copy, overlaps its files or repeats its node
waits for the transfer; disjoint work runs. The next execution pass transfers the
copy once the destination is free, and task completion still requires it. The
coordinator capsule lists the copy as `transfer_pending`
(`assignment_checkouts_settled_by_runtime`). A later real refusal (a conflict the
resolver cannot settle, an unknown edit, a switched branch, a refused output)
ends the record (`ASSIGNMENT_WORKTREE_TRANSFER_REFUSED`) and the runtime then
keeps the copy separately (see below). If the earlier sprint task's only overlapping
work has not started and the scheduler holds that node for this task, the two
would wait for each other; the completed transfer then lands first
(`ASSIGNMENT_WORKTREE_WAIT_CYCLE_RESOLVED`) and the unstarted node starts on the
combined destination.

A copy provisioned from a checkout with uncommitted files carries those files as
its seed (recorded in the baseline journal). Only the worker's own changes against
that seed are transferred or checked against the node's scope: an unchanged seeded
file is never transferred, so newer edits of the checkout stay. A seeded file the
worker itself changed outside its scope is still refused as
`assignment_worktree_outside_scope`.

The number of supported changes has no fixed cap in the ordinary route. Cortex
prepares per-file diffs and applies them in one Git operation. The ordinary
reader still limits each file whose bytes it reads for the patch to 4 MiB. Git
transport and supported file-type checks still apply. The legacy clean-checkout
patch route retains its 64-file and bounded patch limits.

Both the initial execution pass and the live refill pass settle eligible
worktrees. Dependents can use an integrated result when a resource slot is
free. Uncertain effects retain the checkout and custody record and block
completion. See [Core selection and integration](../../../crates/cortex-core/src/workspace_worktrees/assignments.rs)
and [Git patch transport](../../../crates/cortex-core/src/workspace_worktree_git/integration.rs).

A same-revision retry after a service restart or a cleared obstacle uses the
original isolated checkout when Cortex confirms the predecessor's exit, revokes
its access and reconciles its commands. Cortex binds the observed files to the
new assignment and checks them again before launch. The worker's partial
changes stay in that checkout until a completed result passes integration.

#### Build caches in isolated copies

A fresh assignment copy would otherwise rebuild every dependency. The runtime detects the toolchains from files in the checkout (`Cargo.toml`/`Cargo.lock`, `package.json` with an npm, pnpm or yarn lockfile, `pyproject.toml`/`requirements.txt`, `go.mod`, Gradle build files; the root and its direct subdirectories) and, before the first command in a copy, seeds ignored dependency output from the base checkout. It composes environment for every command it launches there, so models need not know about it.

- **Rust.** A shared `CARGO_TARGET_DIR` is never used, because Cargo's build-directory lock would serialize parallel builds. Each copy gets its own `target`, copied from the base checkout's `target` with `cp -a --reflink=auto` when the base build is idle (no held `.cargo-lock`) and was made by the current compiler (`.rustc_info.json` carries its commit hash). Where the filesystem clones copy-on-write (observed by a real probe between the two directories) the cap is 32 GiB; otherwise only a base `target` up to 2 GiB with enough free space is copied, and a larger one is skipped. Hard links are never used because Cargo rewrites fingerprints in place. `CARGO_HOME` stays the shared default download cache. On ext4 without reflink a large `target` is therefore not seeded and the copy builds as before; a compiler cache such as sccache is outside what the runtime installs.
- **Node.** `node_modules` is copied into the copy only when the copy's lockfile is byte-identical to the base lockfile (npm also needs the base `.package-lock.json`), the copy has none, and the size is within the same caps. Copies are renamed into place atomically; a writable `node_modules` is never shared. Otherwise `npm_config_prefer_offline=true` makes the install use the shared `~/.npm` cache.
- **Python, Go, Gradle.** Only download caches: `PIP_CACHE_DIR`, `GOMODCACHE`, `GRADLE_USER_HOME`. A variable already set, or a usable user-level default (`~/.cache/pip`, `~/go/pkg/mod`, `~/.gradle`), is left unchanged; otherwise it points at a private directory below `<project>/.tmp/cache`. Virtual environments are never shared.

Seeding is attempted once per copy, is best effort, and never blocks a command. The per-project cache below `.tmp/cache` is bounded (4 GiB; the oldest files are evicted) and is project scratch removed with the project's `.tmp`; the runtime's cleanup rules for scratch apply, and builds are not asked to clean it. The task's `ENVIRONMENT_PREFLIGHT` facts, and so the recovery capsule, carry a `build_caches` entry naming the detected toolchains, the configured variables and the cache root, with the note not to delete them. See [build cache](../../../crates/cortex-core/src/build_cache.rs).

#### Worker checkout cleanup

Isolated worker checkouts are kept only as long as something needs them, and
the runtime guarantees their removal. Removal deletes the directory (including
build outputs and dependency folders such as `target/` and `node_modules/`),
the Git registration and the checkout's own `cw/assignment-*` branch, and
records `ASSIGNMENT_WORKTREE_REMOVING` and `ASSIGNMENT_WORKTREE_REMOVED` with the
reclaimed bytes. The removal intent is recorded first, so an interrupted
removal is finished by the next pass without a second proof.

- After a successful transfer the checkout is removed once its content is
  proven integrated: HEAD is still its base, the index is clean and the files
  of the recorded transfer still have exactly the recorded digest. Review and
  verification read the destination, never the source. A copy edited after its
  transfer is kept.
- A finished task (failed, cancelled, completed or deleted) and a checkout
  retired without effect lose copies that provably hold no change. A copy with
  unintegrated changes is kept until the owner's retained-checkout decision:
  requiring the integration removes it after the transfer, keeping it
  separately preserves it, and only the owner's explicit discard decision (below)
  deletes it. The runtime never discards unintegrated changes on its own.
  Copies the owner or coordinator chose to retain, and copies that keep two
  versions of an ignored file apart, stay.
- Paused tasks keep the copies a resume needs and lose only integrated ones.
- Review checkouts are removed when their review settles (see the review
  checkout recovery at service start).
- A reconciler runs at service start, when a task driver ends (at most once a
  minute) and hourly, in bounded passes of at most 16 removals under the
  repository lock. It also handles registered `cw/assignment-*` and
  `cw/review-*` checkouts that no store row names: a clean one whose commits
  are all reachable from another ref is removed; a dirty one, one with unique
  commits or a locked one is only reported. A recorded checkout whose directory
  is gone has its administrative entry pruned and its branch deleted when it
  still points at the base. Kept copies are logged with the reason.

Limits: in the ordinary route the proof covers the files of the recorded
transfer; changes outside the worker's scope were never transferable and are
not rechecked after integration.

**Discarding a copy with unintegrated changes.** The runtime never discards a
copy with changes by itself, and it no longer asks the owner about copies. A
checkout question an earlier release left open for a retained worker checkout
that holds changes (uncommitted, untracked or unmerged commits) still offers
**Discard the worktree and its changes** and **Save a patch, then discard the
worktree**. The runtime appended these two options itself; a model cannot
author, recommend or decide them, the recovery decision tool
has no discard decision, and a technical question carrying one is never
auto-decided by the technical timeout. Each option lists the changed files (the
first 50 by path, plus the full count), their size and the unmerged commit
count, and states that the deletion is permanent. The client sends it only after
the owner ticks the confirmation; the service refuses the answer unless it
carries the exact confirmation text after the option label, and refuses it
when the copy changed since the question was shown (the decision is bound to a
digest of the file list, sizes and head commit).

The decision is recorded as `ASSIGNMENT_WORKTREE_DISCARD_DECIDED` (owner,
`file_list_digest`, file count, bytes, commits, `save_patch`) together with a
retirement of the checkout. The next cleanup pass then removes the directory,
its Git registration and its `cw/assignment-*` branch through the ordinary
removal path (intent recorded first, so an interrupted removal finishes
without a new decision), after re-checking the copy against the recorded
digest. With the patch option, the whole difference from the base (commits,
working changes and untracked files; binary-safe) is first written to the
task's `attachments/` folder in the project store, and
`ASSIGNMENT_WORKTREE_REMOVED` records its path and SHA-256; if the patch cannot
be written the copy stays. The owner can still keep or require integration
instead; discard is irreversible.

#### Retained checkout decisions

When checking a retained worker checkout, Cortex recognizes reproducible directories from files written by their tools. It checks the signature in `CACHEDIR.TAG` for tagged caches such as Cargo build output, the environment configuration and interpreter for Python virtual environments, and installation metadata against the tracked lockfile for npm packages. These ignored files stay in the source checkout even when the destination has no installation. Changes to tracked source and dependency manifests follow the ordinary transfer rules.

An ignored file the task declared as its output (named in its scope, objective,
result, goal, plan or report artifacts, for example a built APK) is carried by the
runtime itself, also inside a cache and without an owner decision. It is copied to
the same path in the destination when the destination has no such file, or when
the destination holds a version the runtime wrote there itself (an earlier
`ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED`, or a copy of an interrupted
transfer); each copy is recorded with its fingerprint and the version it replaced.
A different destination version the runtime cannot account for is not overwritten:
both versions are kept (the source version in the retained copy, which cleanup
then keeps) and the transfer of the source files continues.

The runtime decides what happens to a copy it could not transfer; the owner is
never asked about a worktree, a step's temporary copy or its transfer. Each
decision is recorded as `CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME` with the
`decision`, the `blocker` that stopped the transfer and the reason (`why`):

- A copy with nothing missing from the project (every commit and changed file
  is already there) is retired (`decision: retire`) and the cleanup pass removes
  it; see the automatic removal above.
- A copy whose node failed or was cancelled holds no accepted work and is kept
  separately (`decision: preserve_separate`; `ASSIGNMENT_WORKTREE_RETIRED`,
  reason `runtime_retained_unaccepted_checkout`, `closed_by: runtime`).
- A clean transfer is integrated as usual.
- A copy holding accepted work whose transfer conflicts or cannot apply (for
  example its files overlap uncommitted changes in the project folder, or an
  unsupported change) is kept separately and untouched (`decision:
  preserve_separate`; `ASSIGNMENT_WORKTREE_RETIRED`, reason
  `runtime_retained_checkout`, `closed_by: runtime`). The task continues in the
  project folder and its required checks catch anything missing.
- A record whose folder is gone is closed (`decision: retire`) instead of
  holding the plan, also when the folder that held the task's copies was removed
  as a whole, provided the project's Git directory is present and no longer
  registers the copy (an absent folder alone may be an unmounted volume).

Nothing is transferred from a copy kept separately; its folder and branch stay
(cleanup never removes it, and purge refuses while it exists), and the
coordinator capsule lists it as `kept_separately` (with its `blocker`) so the
plan delivers that work again where needed. A copy with changes is never
discarded automatically. A plan submission is not held for any of these copies.
The coordinator cannot ask the owner instead: its `ask_owner` decision for a
checkout is refused with `owner_question_process_matter`, and the owner-question
gate refuses wording about a step's temporary copy or its transfer.
See [retained-checkout decisions](../../../crates/cortex-core/src/workspace_worktrees/assignments/disposition.rs).

Only the witnessed pair of different auxiliary files that blocks a transfer the
owner required earlier is confirmed in a scoped turn of the task coordinator: a
checked decision keeps each file where it is and continues the source transfer.
The runtime checks both file versions, the active plan, the recorded scope and
the custody rules again before applying the transfer; review and verification
still apply. An `ask_owner` decision recorded by an earlier turn keeps the copy
separately instead. An unavailable route, a timeout or an unusable reply is
retried with backoff from 60 seconds to 30 minutes, including across restart.
[Coordinator recovery](../../../crates/cortex-core/src/workspace_worktrees/assignments/disposition/consultation.rs)

Checkout questions opened by an earlier release stay answerable and their
recorded choices still govern their original checkout. With **Keep integration
required** the runtime retries the transfer from the retained worker checkout;
a clean transfer is integrated, and one that then conflicts is kept separately
as above instead of a follow-up question. An unanswered earlier card the runtime
itself had opened is parked and settled by the runtime the same way.


When an ordinary transfer stops before its receipt is recorded, Cortex compares
the observed destination with the retained versions. A complete match to the
post-transfer files records the receipt without writing again. A complete match
to the pre-transfer files allows the normal guarded retry. For a mixed result,
the coordinator can request one fresh observation of the same retained evidence.
If the files still disagree, the coordinator asks the owner to restore a complete
version and request another check. See [transfer recovery](../../../crates/cortex-core/src/workspace_worktrees/assignments/interrupted.rs).

When planning independent package qualification, give the build step the paths it actually modifies. Separate archive-only checks from source changes so they can run without claiming write access to the checkout.

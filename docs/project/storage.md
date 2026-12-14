# Storage and recovery

## Where the database lives and how it moves

Each logical project has one live SQLite database per channel. Linked worktrees
resolve to the same main project root for storage only. In Workspace, a
registration still identifies its exact canonical checkout. Drafts, execution
bindings and review actions are scoped to that registration; sharing history
storage does not let a sibling checkout open or change its tasks. New tasks in a
linked checkout retain its exact path and a verified store binding in an
additive format-12 table. An unavailable checkout does not invalidate the main
checkout's history or move the linked tasks. Older builds that only understand
main-root task records refuse such a populated store rather than retargeting
its tasks. By default release uses
`$XDG_STATE_HOME/cortex/projects/<key>/.cortex/cortex.sqlite3`, with
`~/.local/state` as the default XDG state root. Workspace Dev uses
`$XDG_STATE_HOME/cortex-workspace-dev/state/cortex/projects/<key>/.cortex-dev/cortex.sqlite3`
with the default Dev service configuration. An extracted Dev run supplies its
own isolated state root. The runtime derives `<key>` from the sanitized
canonical project basename and the first 32 hexadecimal characters of the
SHA-256 of the canonical project path. There is a separate directory for each
project, and Dev opens only its own channel.

The service tracks scheduler ownership by logical project, channel and store
location. A linked registration cannot use another checkout's live runtime.
It reports `scheduler_owner_busy` while the local owner is opening or active.
The supervisor queues at most one retry per registration and skips known
local conflicts until the owner is gone. Removing a registration detaches
it without stopping live work. Adding that checkout again restores its
identity and requires explicit activation before automatic recovery resumes.

Registry writers serialize marker checks and publication separately from
runtime status reads. A writer compares the registry under its file lock
with the snapshot it edited. A changed snapshot fails with `registry_changed`.
After atomic replacement the service updates its in-memory view even if
syncing the parent directory fails, and reports the durability error.

For a home store, the project keeps a private `<project>/.cortex/cortex.sqlite3` location marker
(or the same name under `.cortex-dev`). It is a small SQLite file that binds
the project, channel and store identity to the home database. It carries no
task history. The same project directories can also hold channel ownership
files. Published Markdown, drafts, and the newest-first `pipeline.md` live in
the home store beside its live index. Back up the channel's projects directory
as well as the checkout. A checkout archive alone does not preserve task history.

On local Linux filesystems, reopening a relocated project uses the existing
`.access.lock`, `.core-owner.lock` and `.scheduler-owner.lock` in the marker
directory without writing to them. The service still takes the required
locks before opening the writable home store. A read-only checkout can
therefore display saved history and pending questions. Creating a missing
marker or lock, relocating an old store and changing checkout files require
write access to the project.

The Workspace service keeps sidebar read status in its own private,
channel-local machine state under `sidebar/seen.sqlite3`. This database is
separate from the project stores; it does not change their storage format or
install locks. Back up this machine state separately to preserve read marks.

| Open mode | Existing layout | Writes on open |
| --- | --- | --- |
| `Initialize` | Validates the home binding or handles an eligible old project-local store | Creates a fresh store or performs migration, then installs missing additive schema and indexes |
| `RuntimeValidate`, `LiveReadOnly` | Validates the home binding or reads supported legacy layout | No relocation, migration or schema repair. Normal SQLite WAL/SHM housekeeping is allowed |
| `InspectImmutable` | Validates the existing binding and reads a checkpointed store under the access lock | No creation, migration, checkpoints or repairs |

An initializing open checks both locations under the project access fence.
A home store with a matching binding can restore a missing location marker
when its canonical project root and directory identity still match. Removing Git metadata from that same directory preserves the existing store. If Git metadata exists at both checks its recorded device and inode must match. A missing marker for a previously non-Git project cannot be reattached automatically after Git appears. Conflicting source and
destination databases, a marker for a different location, or a missing or
foreign destination are refused. Keep both locations and migration backups when
an open reports a conflict. See [format migration](format-migration.md) and
[Workspace channel stores](../cortex-workspace/backlog/CW-S12.md).

Relocation of a supported project-local store first fences ordinary access and
persistent SQLite connections. Format 11 is upgraded with its verified backup
before the format-12 move. The runtime copies SQLite and its document tree into
a private home staging directory, checks the source snapshot and copied files,
and rewrites store-owned paths. It installs the verified destination before the
atomic project-side marker replacement. The private copy of the original store
is first retained under the project-side `.migration-backups/relocated-<store-id>/`; the service then removes it (see below).
An interrupted switch resumes only with matching retained evidence. An
occupied or stale destination is validated or refused, and stale staging can
be quarantined in the state tree. The runtime also refuses a relocation with
pending publication files or a linked checkout inside the old store.
Workspace shows “Moving project history…” while its runtime performs a
fenced relocation. A first home-store creation also preserves an existing
private project routing file, with its original bytes retained under
`.migration-backups/relocated-pre-database-routing/`.
The older offline format restore primitive applies to project-local stores.
It refuses relocated databases and location markers with
`relocated_store_restore_unsupported`.

### Administering home stores

`cortex-owner-tools project-stores list` reports stores in the tool's compiled
channel, with each store ID, canonical project path, directory size, last
successful writable initialization and whether originals remain. A missing
or unavailable checkout is reported separately from an accessible one.

`cortex-owner-tools project-stores delete STORE_ID --confirm` removes the exact home
store after exclusive checks and clears its matching checkout marker when
the checkout is accessible. If it is unavailable, the command retains the
removal intent so the owner can retry the same ID once it returns.
`cortex-owner-tools project-stores cleanup-original STORE_ID --confirm` removes the
retained relocation originals from an accessible checkout. Run original
cleanup first if you want to remove both copies. User-scope
`cortex-owner-tools uninstall` preserves the home project-store tree.

### Project history lives only in the state root

Every project database lives only in the channel's state root, on the system
disk. Whenever the Workspace service activates a project (at service start for a
project that was active, otherwise on first open) it opens the store for writing
and, when it finds a project-local store (`<project>/.cortex/cortex.sqlite3`, or
`.cortex-dev`, including a format-12 store that an earlier build returned to its
project and marked with `.returned-store.json`), moves it itself. The open runs
in a blocking task off the service's request path, so the UI stays responsive and
shows “Moving project history…”; the service also logs `moving project history of
<project> to <home>` and `moved project history` lines on stderr.

The move is the fenced relocation described above: the database is copied with
SQLite's backup API under the exclusive access lock, the published Markdown tree
and report folders are copied beside it, and both copies are verified (integrity
check, every catalogued table's contents and every file's digest) before the home
copy is installed and the project keeps only its location marker. The marker of
a returned store is discarded and the copy gets a fresh binding. After the
verified switch the service removes the retained project-side originals
(`.migration-backups/relocated-<store-id>/`) of the store that this activation
moved; originals of other stores are left alone (remove them with
`project-stores cleanup-original`). A crash at any point leaves either the untouched source or a
verified destination: stale or partial staging is deleted and redone, and the
source is never removed before the destination is verified. If removing the
originals fails (for example a busy store) they stay for `cleanup-original`.

A refused relocation never fails the activation. When the move is refused for
too little free space on the state filesystem (the source size plus 10%,
`store_relocation_no_space`), pending publication files
(`store_relocation_pending_publication`), a Git workspace inside the store
(`store_relocation_linked_workspace`), a verification mismatch
(`store_relocation_conflict`, `migration_integrity_failed`) or a busy store
(`busy`), nothing has been switched: the service logs the code, opens the store
in place and the project is active; the next activation tries the move again.
Only genuine corruption or unsupported formats (`unsafe_storage`,
`unsupported_storage`, binding mismatches) still fail the open. Linked worktrees share their main
checkout's store, so opening any of them moves the same store once. Read-only
opens never move a store. No owner command returns a store to its project:
`project-stores return-to-project` was removed, and a store returned by an older
build is moved back to the state root the next time its project is activated.
The copy that return left under
`cortex/projects/.migration-backups/returned-<store-id>/` is retained history
the owner may delete by hand.


The writable format-12 installer maintains `native_worktree_starts` for Start
intent, provision evidence and cleanup disposition. `task_workspaces` retains
the execution root; checkout authority is verified against the provision record,
not a desktop projection. This adds neither a store nor a format change.
See [worktree recovery](../cortex-workspace/consistency-and-recovery.md#worktree-start-and-cleanup).

Each channel's project-side marker directory keeps itself out of `git status`: a
writable `Initialize` open creates `<project>/.cortex/.gitignore` or its Dev counterpart containing `*` (which also
ignores itself) when it is absent. It is written without following a link and
never replaced, so an existing file is left as it is; read-only and inspection
opens never create it. The project's tracked `.gitignore` and `.git/info/exclude`
are unchanged by the store open. Separately, runtime scratch setup adds local
Git exclusions for existing marker directories so confined commands can skip
them without reading their internal ignore files.

A normal writable `Store::open(.., OpenMode::Initialize)` installs additive schema
groups and upgrades format 11 to 12 under the migration lock with a verified
private backup. `OpenMode::InspectImmutable` does neither: it validates the
existing directory, database and access lock without creating them, and uses an
immutable read under the exclusive access lock. A nonempty WAL is refused as
`storage_inspection_requires_checkpoint`, never ignored or checkpointed by the
inspection. Close writable runtime connections normally before inspection.
Missing optional tables remain absent; open normally before using endpoints
that need those tables. Format 11 still reports
`legacy_storage_migration_required`; format 10 and unknown formats fail closed.
This constructor contract does not make later explicitly requested Store
operations read-only.

Live gateway, external-tool relay, runtime startup, configuration API project reads,
Workspace product review-action reads and owner command-control/retention callers use `OpenMode::RuntimeValidate` (or `LiveReadOnly` for projections) instead.
This validation-only mode takes the ordinary shared access lock and reads current
committed WAL data alongside other runtime connections. It never migrates,
repairs schema or backfills rows, and retains the same format-11 migration-required
and format-10/unknown rejection rules. It permits normal SQLite WAL/SHM creation
and checkpoint housekeeping, so it is not a non-mutating inspection surface.
Exclusive maintenance still fences these shared opens; it is not bypassed.

Local Code's **Edit** action uses the shared runtime open and an ordinary WAL write
when the file-lease schema is installed. Live read snapshots can continue during
lease acquisition. A missing store, a format-11 migration, or a wholly absent
lease schema group still requires the exclusive initialization path. A partial
lease schema is refused. A conflicting writer or exclusive storage operation can
still block an edit, and reading a file never initializes storage.

SQLite records task and requirement revisions, assignments, attempts,
instruction delivery, candidates, check evidence, resource ownership and
idempotency keys. Published reports are immutable Markdown files. Bounded cursor
reads apply to both report bodies and catalogues.
The additive format-12 `fact_memory` table stores bounded source observations
with their task, published report, assignment, attempt, plan revision, code
path and SHA-256. It records typed failures in the same transaction as the source
result and cascades on source report or task purge. Each channel retains its
own memory. Freshness is evaluated against the receiving checkout when the
strategy selects facts, since different linked worktrees can contain different
bytes at the same path. See [source-backed fact memory](../features/knowledge-routing/index.md#source-backed-fact-memory).

Changing work uses an isolated workspace and a candidate snapshot. Integration
requires the exact candidate digest and expected project base revision. Runtime
operations use an operation lock, pre-write journal and atomic replacement;
partial or unknown outcomes remain recoverable states.

After a crash, reconcile the existing attempt and owned processes before
starting another attempt. Old sessions cannot mutate current state. Cleanup
removes a workspace only after exact publication or an explicit abandonment;
conflicts, failed reads and missing copies are retained.

Each project store has one FIFO writer with 128 ordinary queue slots and eight
reserved slots for Workspace owner draft creation and live settings. Ordinary
work cannot consume the reserve or overtake an accepted owner job, and owner jobs
do not jump ahead of accepted ordinary jobs or their deferred display writes.
A full owner reserve is refused before enqueue (`owner_queue_busy`); ordinary
submissions fail promptly with `busy` unless their caller explicitly uses the
two-second ordinary admission wait. Neither rule sets a commit deadline: an
in-flight job or SQLite lock can still delay the writer.

A separate per-project setting lane accepts at most eight requests at a time,
including its active request. It does not wait for the general execution-control
lock. Each change writes its admission and finish receipts and the settings event
in one transaction, for next use; it does not reconfigure an active engine
session. Draft and live settings requests replay the original receipt for the
same identity and payload; a changed payload on that identity is refused.
Sprint membership uses the saved project overlay with the machine-state lock
and the store's draft guard. It is a separate operation from draft creation;
a failed link does not erase the draft.

Task state is durable before recovery decisions. In-memory state may accelerate
reads but cannot be the only record of a mutation or background-task failure.

## Commit durability

The writer groups commits. Ordinary write bodies (`StoreExecutor::write`) that are
already queued run together in one `BEGIN IMMEDIATE` … `COMMIT`: at most 64 bodies,
and no further body is taken once the group has run for 2 ms. The writer never waits
for companions, so a lone write commits at once. Each body runs inside its own
savepoint. A body that fails is rolled back alone and gets its own error. The other
bodies of the group still commit. Every reply, success or failure, is sent only
after the shared COMMIT returns, in submission order. A caller therefore never sees
success for a write that is not durable, exactly as with one commit per write. If
SQLite rolls back the whole transaction (for example a full disk or an I/O error),
nothing in the group committed and every body that had succeeded gets that error.
Jobs that manage their own transactions (publications and owner jobs) are never
grouped: they end the group and run alone, in FIFO order. The owner reserve and the
order of deferred display writes are unchanged.

Read-only document tools (`read_report`, `read_draft`, `list_reports`,
`tools_discover`) run on the reader pool, against a WAL snapshot, and never queue
behind the writer or its fsync. A reader-pool store refuses every write with
`storage_read_lane`. A same-task read that needs crash reconciliation is repeated
whole on the writer. Background report reads use the exact committed edition and
leave publication recovery to the writer. The `REPORT_PAGE_READ` receipt of a report page is submitted to
the writer without waiting for it, so the reply does not wait for its commit. It is
an ordinary grouped write with `synchronous=FULL`, ordered before every later write
of the same process, including the review result that relies on it. If that write
fails, the review gate still finds the report unread and asks for it again. An
oversized reply still uses the writer to store its deferred body.

Every commit uses `synchronous=FULL`, with one exception. A batch of deferred display
writes (`StoreExecutor::write_deferred`, such as streamed worker message chunks) that
commits on its own uses `synchronous=NORMAL`. The first fragment after 40 ms of
stream inactivity is due immediately. A continuing stream batches for up to 40 ms,
with earlier flushes at 64 fragments, before an ordered publication or owner job,
or at shutdown. Work already on the writer lane can extend the queue wait. In
WAL mode that commit does not wait for an fsync of the log. The connection is back
at FULL before the next write, and a later FULL commit makes every earlier relaxed
commit durable together with its own. The risk is limited to a power failure or an
operating-system crash, never a process crash. It can lose the newest display rows
committed since the last FULL commit. The database stays consistent. State
transitions, results, receipts, owner actions and every other write commit FULL,
and so do deferred rows that commit in the same group as such a write.

The read-coverage receipt of a `project_read` (the `native_file_read` row of
`runtime_requests`) also commits with `synchronous=NORMAL` (`Store::write_relaxed`)
instead of its own FULL commit. It is committed at once and visible to every reader,
so each decision that relies on coverage (review completion, `result_submit`, a write
precondition) sees it, and the next FULL commit, which each of those decisions is,
makes it durable. After a power failure or operating-system crash only the newest read
receipts can be missing: the read is then treated as not done and is asked for again,
never claimed. A write's own coverage receipt remains a FULL commit.
`project_read` pages a file without loading it: the whole-file SHA-256 and line count
come from a cache keyed by the exact file state (device, inode, size, mode, mtime and
ctime in nanoseconds), computed in one streaming pass, never cached while the newest
timestamp is under two seconds old, and recomputed after any change.

Review assignment claims commit before the runtime builds the reviewer packet.
Checkout reads, hashing and Git run outside the writer lane. A separate
transaction validates the active assignment and prepared inputs and records
the packet and its starting evidence together. Events for other tasks can
commit while the packet is being built.

## Rust Core storage domain

The additive `crates/cortex-core` library preserves SQLite application ID
1129467218 and format 12, WAL, foreign keys and synchronous=FULL (NORMAL only for
deferred display batches, see [Commit durability](#commit-durability)). It is the
store of the Rust runtime. Project/channel resolution selects only
the selected, isolated state root. Disposable tests never migrate the owner's store.

`store::documents::Publisher` combines owned file-backed drafts, immutable
reports, one newest-first `pipeline.md` per task, edition/provenance metadata,
thread-scoped request receipts, bounded catalogue/content pages and durable
publication-intent recovery. Templates are compiled into the Rust library.
The draft-write receipt records a missing ID marker as a settled refusal. A replay checks the original operation and argument digest. On startup, an active task can recover the same refusal from a matching attempt’s complete retained input and the original request digest. A clipped input or an ambiguous file replacement leaves the receipt unresolved. Acknowledging an unknown replacement preserves that uncertainty. Certification can use a subsequent result once its current review and verification have passed.

Report bodies stay in Markdown files, not SQL request receipts.
`cortex_core::pipeline::sync` publishes generated editions directly under
the `runtime` principal, with the edition, provenance and receipt in one
SQLite transaction. It uses the same durable file intent, replacing rename
and directory synchronization as ordinary publication. Committed edition
cleanup can be retried independently of the durable publication. Older pending
pipeline drafts resume under their original receipt. Worker publication uses
owned file-backed drafts. Callers must
supply already authenticated task/thread identities: the library is not a
transport authorization boundary. Reads in writable modes reconcile the selected
task under a publication operation lock; immutable inspection never reconciles.
A file/digest conflict is an error, not evidence of publication success.
A published file whose digest was verified in its exact current state (inode, size, mtime and
ctime) is not re-read for the next publication, catalogue or page; any change of that state forces a
real hash. A publication keeps the previous pipeline by a hard link instead of a second copy, and
recovery drops that link if an install was interrupted before the replacing rename.
Recovery removes private staging files left before the complete intent was installed. Initializing
opens write the header pragmas only when they differ, and a process skips the per-table column
check for a schema cookie it already validated. Recovery capsule sections read only the newest rows
that can fit their budget; an inexact total carries `total_is_lower_bound`.

Initialize never opens an existing database file with a plain descriptor:
closing it would drop the process's POSIX locks, including those of live SQLite
connections, and let another process delete the live WAL/SHM and corrupt the
store. A missing database is created `O_EXCL` with mode 0600 and an existing one
is only validated (`create_private_database` in
`crates/cortex-core/src/store/locks.rs`).

Writable initialization upgrades only format 11 under the exclusive access
fence and retains a verified logical SQLite backup (including committed WAL
rows) in private `.migration-backups/`. A failure before commit rolls back any
uncommitted changes without copying the backup over the main database. The backup
may remain; restoring it is a separate, explicit offline operation.
Non-initializing format-11 opens report
`legacy_storage_migration_required`; format 10 and unknown formats fail closed.
The upgrade also accepts the shapes the retired Python runtime wrote for format 11,
and validates the complete expected format-12 schema inside the migration
transaction, so an unsupported shape rolls back with the main database bytes
unchanged. Refusals carry a human-readable message and a stable reason
(`CoreError::storage_diagnostic()`); when the canonical store holds no project
records, Release reports `legacy_storage_root_detected` if older storage exists
under `.codex/cortex` (names and metadata only; nothing is moved, and Dev never
inspects it). See [format migration](format-migration.md#opening-python-era-projects).
Explicit offline restore requires stopped access, confirmation, the backup's
expected SHA-256, compatible application/format and integrity validation. It
checkpoints the current database before replacing it, fences mutable Rust
connections (read-only providers detect replacement before reuse), and replaces only the database bytes, not Markdown/drafts or engine
state. Cooperative locks do not exclude arbitrary same-user or old independent
writers. Restore is not automatically performed merely because a read fails.

`OpenMode::LiveReadOnly` is the native desktop projection mode. It opens an
existing format-12 database read-only, observes committed WAL and never installs
schema or writer hooks. Its short read transactions take the existing shared
access lock, and inode replacement is detected before connection reuse. SQLite
may perform normal WAL/SHM housekeeping; this is not strict immutable inspection.
`InspectImmutable` remains the non-mutating, checkpoint-required inspection mode.
Neither mode can call `Store::write` or migrate a legacy store.

The full task description stays in `workspace_tasks`. Native detail reads can
fetch it by project and task ID, with its version from the same read transaction.
Board, page and delta projections keep their existing byte budgets; an oversized
description remains in the store and is not embedded in those replies. See the
[Workspace read API](../cortex-workspace/protocol.md#native-desktop-read-api).

Scoped checks are `cargo build -p cortex-core`, `cargo test -p cortex-core` and
`cargo fmt --check -p cortex-core`. Passing them is library evidence only, not
release or installed-client qualification. See [architecture](architecture.md#native-host)
and the [release gates](verification.md).

## Workspace adapter tables

The Cortex Workspace adapter adds an optional, additive table group to the project store: `workspace_projects`, `workspace_tasks`, `workspace_executions`, `workspace_starts`, `workspace_requests`, `workspace_outbox_state` and `workspace_outbox`. The group is installed only by a normal writable open, with the other schema groups, and the store format stays 12. A store without these tables remains valid. A partial group fails closed. Splitting a project copies only that project's adapter rows and counters. Public invalidation hooks are TEMP triggers installed per Store connection only when the adapter tables are available, not persistent dependencies on Workspace code for independent or older SQLite writers. Writable initialization removes the previous persistent outbox hooks in the schema transaction; non-initializing opens leave main unchanged, including any legacy hooks awaiting a writable repair. Legacy hooks are not duplicated by TEMP hooks. The connection-local hooks and transactional guarantees are described in [consistency and recovery](../cortex-workspace/consistency-and-recovery.md).

A successful Core write that recorded row changes can wake the active Workspace
reader for the same logical project and channel in the same process. Each key
keeps at most one pending wake, not a list of commits. A wake itself does not
assert a new outbox row. It is separate from the SQLite hooks and
has no effect on durable ordering or the storage format. On Linux, WAL activity
in a verified home store can wake the reader for writes from other processes.
Every reader keeps its [periodic fallback](../cortex-workspace/consistency-and-recovery.md#native-desktop-reads).

## Routing history

An additive group of two tables records local routing outcomes: `routing_outcomes`
(one row per routed coordinator segment or worker or review assignment, with
role scope, task type, tier, engine, model, effort, outcome, first-pass flag,
rework, review, verification and escalation counts, and optional duration,
prompt count and tokens) and `routing_cells` (decayed aggregates per scope, task
type, engine, model and effort). Like the other groups it is installed only by a
writable Initialize open with `CREATE TABLE IF NOT EXISTS`; the store format
stays 12 and a store without the tables stays valid. Read-only and inspection
opens leave it untouched, and reading history from a store without the group
returns nothing.

Outcomes are derived from the task's own recorded events when it reaches
`COMPLETED`, `FAILED` or `CANCELLED`, in the same transaction as that state
change but in a separate savepoint, so a recording failure cannot affect the
state change. Recording a task again replaces its rows and corrects the cells by
the difference. Infrastructure failures and owner-stopped work are recorded as
`cancelled` and add nothing to the cells.

A coordinator is recorded per segment, not per task. Segments are bounded by the
recorded route pins and escalations, and a segment counts only if the coordinator
was actually dispatched on it. Verification failures and review change requests
count only inside the segment where they happened. A segment ended by an
effort or model escalation is a failed observation with one escalation. A
segment ended by an availability switch, an owner pick or a legacy switch is
`cancelled`, so a provider loss is not capability evidence. The final segment is
first-pass only if it had no failures of its own, so a replacement that finishes
without rework is a success, and a terminal failure with an infrastructure class
is `cancelled`. Unknown tokens and durations stay
NULL, never 0. Cells decay with a 30-day half-life. Deleting a task removes its
raw outcome rows; the aggregated cells remain. The policy that reads them is
described in [routing history](../features/routing-and-fallback/index.md#routing-history).

The observed-cost journal used for relative model cost is not part of the project
store. It is a private machine-level file; see
[observed relative cost](../features/token-and-plan-usage/index.md#observed-relative-cost-per-model-and-effort).

## Attempt tree listings

Each worker attempt records a project observation when it starts and when it
publishes (`attempt_revisions`). Only the start capture keeps its full tree
listing, which the attempt's own publication checks compare against while its
process lives. When the process registry records a confirmed exit, that listing
is dropped; kind, head and
digest stay. Publication captures store kind, head and digest only. A writable
store open clears listings that already qualify. The space is reused by later
writes; the file shrinks only after a `VACUUM`, such as the one task retention
runs below.

## Runtime indexes and offloaded worker activity

During ordinary desktop activation the fenced executor initializes the store
once. An existing project-local database can require a preliminary relocation
and cleanup pass. A transient access conflict during executor startup has a
two-second retry budget with backoff. The scheduler ownership check remains
exclusive. No command, task recovery or worker launch is retried by this path.

Conversation worker dispatches use the additive `trusted_channels_by_worker_attempt` and `runtime_events_configured_channel` indexes to find the configured route of the exact attempt. Initializing opens install them in the existing format; inspection and read-only opens leave the store untouched. When either index is absent, that historical route is unconfirmed until an initializing open installs them. The lookup excludes malformed event JSON. Historical worker roles use the native delivery index and the exact assignment and attempt. The additive `runtime_events_worker_outcome` index covers runtime-authored completion and failure events for that same identity. A native terminal update advances the conversation cursor so an open view updates the original row in place.

The history projection also reads `ATTEMPT_ENDED` through the event type
index and requires both the original attempt and assignment. Older dispatches
can show their recorded interruption or failure even if they precede the
terminal update marker.

OpenCode script rows use the additive `runtime_events_code_mode` index to find
commands, report reads and writes by task, channel and time range. The reader
requires one configured channel for the exact attempt. When the indexes are
absent on an older read-only store, the script retains its unconfirmed literal
hints. A worker page suppresses a repeated command only when the step identifies
a broker receipt on the same attempt. Failed steps remain visible.

The `runtime_events_settled_channel_time` partial index covers settled native
turns by task, channel and timestamp. The transcript writer compares the latest
settlement for its active channel to the previous chunk's timestamp before
extending a streamed message.

Cortex keeps a derived list of unresolved command starts. It stores only the
task, start event ID and reference. Journal inserts maintain the list in the
same transaction. The first initializing open backfills it under the store's
exclusive access lock without changing format 12. A reader of an older store,
or one whose command journal was edited, computes the exact list from the
journal. The next initializing open rebuilds affected tasks before readers
resume using the stored list.

Two partial indexes cover assignment references for `WORKER_RELEASED` and
`ACCESS_GRANTED` events. The scheduler uses them when rebuilding active file
reservations and their granted scopes from the current transaction.

The `runtime_question_descriptions` partial index covers question-description
events by task and question identity. The Workspace decision projection and
source reader use the same lookup. A writable initializing open installs the
index on format 12, and older stores without the index still return the stored
questions.

Command recovery looks up `NATIVE_COMMAND_FINISHED` by task and command
reference using `runtime_events_finished_ref`. It reads up to two matches
to detect duplicates. When a finish exists, recovery checks that the reference
belongs to exactly one command in `runtime_requests` and that the channel and
request key match. The write transaction rechecks the observed receipt before
settling a lost launch. A newly bound supervisor keeps its receipt. A prior
finish supplies any recorded exit code without appending another finish event.

The runtime adds `runtime_events_type` on `runtime_events(type, task_id, id)` and `capacity_by_attempt` on `capacity_reservations(attempt_id)`. It also adds `runtime_events_by_tool_call_ref` on `runtime_events(task_id, json_extract(payload_json,'$.tool_call_ref'), type, id)` and the partial `runtime_events_finished_ref` on `runtime_events(task_id, json_extract(payload_json,'$.receipt.tool_call_ref'), id) WHERE type='NATIVE_COMMAND_FINISHED'`, so a tool-call or command-receipt lookup in one task no longer parses every `TOOL_COMPLETED`, `TOOL_AUTHORIZED`, `COMMAND_*` or `NATIVE_COMMAND_*` payload of that task (the first writable open builds them under the exclusive access lock; a lookup that can end on a missing reference took seconds on a large store before). The saved-engine-retry notice read in the board projection names `assignment_ref IS NULL`, so it uses `task_events_by_assignment` instead of parsing every worker-activity `progress` payload. The initializing schema also adds `task_events_by_activity_ref` on `task_events(task_id, json_extract(payload_json,'$.activity_ref'), id)` and `runtime_requests_by_operation` on `runtime_requests(task_id, actor, operation)`, and `host_updates_by_call` on `host_updates(session_id, json_extract(update_json,'$.toolCallId'), seq)` for updates whose `update_json` is valid JSON. The conversation history and coordinator pages find a tool call's earlier updates through `host_updates_by_call`; their lookups name the same `json_valid(update_json)` condition so SQLite can use the partial index. A malformed update is still stored and is never evaluated by it. Worker split-tool lookups use unary `+` on assignment and ordering expressions so SQLite chooses the activity index without `ANALYZE`. These are `CREATE INDEX IF NOT EXISTS` statements in the initializing schema. A writable `OpenMode::Initialize` open therefore installs them on an existing format-12 database, without a format change. Inspection and non-initializing opens never install them. The install runs inside that open's exclusive `.access.lock` and its `BEGIN IMMEDIATE` schema transaction, so a missing index is built once, the first time the runtime writer opens the project. Store validation checks the header, table groups and columns, never indexes. A store without one of these indexes is therefore still accepted, and its lookups are only slower. A store that has them is accepted by a binary whose schema predates them. The same install adds `host_transcript_by_message` on `host_transcript(session_id, kind, message_id)` once the `message_id` column exists, so it is also built when a format-11 store is upgraded. A worker page reads that worker's narration (agent messages whose identity starts with `{attempt}:`) as the range [`{attempt}:`, `{attempt};`) through it, instead of walking every message of the session once per worker. After the install, every initializing open runs SQLite's `PRAGMA optimize=0x10002` with `analysis_limit=1000`: it writes planner statistics (`sqlite_stat1`) for a table never analyzed or grown many times over since, sampling a bounded number of rows, so its cost does not grow with the store. It runs under the same exclusive `.access.lock` in SQLite's own transaction. Read-only and inspection opens neither build the indexes nor write statistics; they accept a store with or without them. On a private copy of a 191 MB release store, the first initializing open built the index and the statistics in 116 ms and 41 ms. No `VACUUM` runs on open: it would rewrite the whole file under the exclusive lock while every read waits, and that store had no free pages to reclaim. Task retention keeps its own `VACUUM`.

Task options keep one canonical full-options contract. Board, catalogue and
roster reads use a hot metadata projection that removes the attachment list
before parsing or serializing the frequently read fields. A complete options
read still returns the same full object as before, including attachments. This
is a read-path optimization rather than a second public options shape or a
storage migration; read-only and inspection opens remain non-mutating.

The event log is authoritative. The [runtime read projection](../../crates/cortex-core/src/read_model.rs)
caches the last event ID, a continuation summary and the completed-result
count for each task. The insert trigger advances an existing row only from
the immediately preceding event for that task. A later event cannot conceal
a gap. Writable initialization removes orphan rows and rebuilds missing or
inconsistent entries selectively. Deleting a task removes its row. Read-only
and legacy opens leave the cache untouched.

Recovery checks the event watermark and matches a cached continuation to
the original task, event ID, event type and payload bytes. A bounded result
count can use the cache only at its recorded completion event. An unbounded
count requires the current event tail. When these checks fail or the cache
is unavailable, readers query the event log.

The worker roster query materializes the task's relevant runtime events once and pre-extracts identity fields before joining current provisioning rows. It retains the current-node and historical-attempt branches, exact attempt and assignment binding, bounded ordering and the existing 1001-row cap. Command details likewise materialize unique broker and command-reference sets before joining event rows. These changes reduce repeated JSON extraction without removing audit events or changing the order exposed to the client. A stale or incomplete read remains subject to the normal bounded cursor and evidence rules.

For a nonempty worker roster, the service looks up routes and refusals in
two queries scoped to that task. Configured routes match both assignment
and attempt. Refusals are grouped by attempt, with missing items taken
from its last refusal.

Storage timing counters are opt-in. Setting `CORTEX_SQL_TELEMETRY=1` before the
process first touches a store records aggregate queue-wait, SQLite and commit
durations for read and write lanes, plus counts over a fixed 25 ms slow threshold.
`cortex_core::store::telemetry::snapshot()` reads the bounded process-local
aggregate. It retains no SQL text, task IDs, paths or request data. Calling
`snapshot()` does not enable telemetry, and the normal process leaves it off.

A read that an owner is waiting on never fails because Cortex itself holds the exclusive access lock. A project's migration or initialization (index install, `PRAGMA optimize`, format upgrade) can hold `.access.lock` for tens of seconds on a slow disk. Owner reads therefore open the store with `Store::open_waiting` (the Workspace service's `LiveReadOnly` opens in `machine/context.rs`, the native projection reader in `core_host.rs`, and the executor's read lanes), and a store opened that way keeps the same wait on every later `read`. The wait polls the shared lock with a growing back-off (10 ms up to 250 ms) in the calling thread, so it adds no threads beyond the existing read lanes, and it ends after `READ_ACCESS_WAIT` (10 minutes). Only a holder that outlasts that still yields `busy`; Workspace clients treat `busy` (and the "project store is busy" diagnostic) on a read as a waiting state, keeping the skeleton or last confirmed view and reading again, never as an error. Ordinary `Store::open` keeps the two-second wait, and mutations, retention and every writable open still refuse `busy` at once rather than queue.

New native command logs record hashes for consecutive 64 KiB blocks in the
private `large_output_blocks` table. Cortex commits the block hashes and
whole-file SHA-256 with the retained output record. `read_large_output`
locates the overlapping blocks by output ID and ordinal, checks the file size
and verifies those blocks before returning bytes. Earlier native logs retain
full-file verification on each read. A replacement worker in the same revision
can page the exact command output from its immediate predecessor's recovered
wait. The original
channel retains ownership of the output. Check acceptance still verifies the
whole file. An initializing open adds this optional format-12 table and newer
artifacts populate it at settlement. Task retention deletes the associated
block hashes with each output record.

An approved host command records its supervisor before release and the
supervisor records the payload identity before exec. The supervisor publishes
exit status and output fingerprints independently of the service's receipt
transaction. Recovery can import that exact status and output at restart or
before resuming a worker wait whose live monitor ended. A live recovery pass
also checks a finished supervisor when its monitor has stalled. If a
service-unit stop also terminates the supervisor and payload, process evidence
can settle the command as unknown. A launch that never reached release settles
as not started.

Worker-panel activity envelopes are redacted before they are persisted. An envelope of 64 KiB or less stays inline in its `progress` event. A larger one is kept whole in the private large-output store under coordinator owner scope, with `tool_result` as its source kind and the event reference as its source reference. The event then keeps bounded 512-byte field previews, `payload_offloaded`, the `large_output_id`, the full SHA-256 and the byte count. The body is read through the coordinator's scoped `read_large_output`, and replaying the same event reuses the stored body. The body is written before the event, so an interruption between the two can leave an unreferenced body, and no cleanup runs for it. Offloading does not rewrite the rows a store already holds.

## Automatic Workspace retention

The Workspace service (`crates/workspace-service/src/storage_retention.rs`) runs one maintenance pass when a local project is activated and then every 60 minutes. A visit never waits for the project's repository lock or the machine lock: when either is held (an owner Git action, or the checkout reconciliation the same activation starts), the visit is reported busy and retried after one minute rather than at the next hourly pass. It archives Done tasks after `autoArchiveDays` (default 7), purges archives older than `retentionDays` (default 30, counted from archive time; a Done task newly archived by sprint closure counts from its completion time plus `autoArchiveDays` instead, and an unknown completion time permits no age purge, see [closing sprints](../cortex-workspace/local-task-execution.md#editing-saved-tasks-and-closing-sprints)) while `automaticArchivePurge` is true (the default), and removes unreferenced attachment files after `unreferencedAttachmentRetentionDays` (default 1). The attachment sweep reads committed answer references from every retained project store, including projects that are removed from the active list and can be added again; if any such store cannot be read, the sweep deletes nothing. Settings and ranges: [configuration](../configuration.md#workspace-storage-retention).

The same hourly pass makes a bounded diagnostic cleanup for the service-owned `engine-logs` and `agent-crashes` directories. It recognizes only the producer's `eirt_<12-hex>` engine directories and `<19-digit-timestamp>-<pid>.log` crash files; engine logs must contain the producer's private `stderr.log` and `observations.jsonl` with a `process_exited` marker. Age is the newest contained file's mtime (30 days), and one `/proc` descriptor snapshot is taken before deletion. It removes at most 128 entries and 64 MiB per pass; uncertain ownership, shape, closure, unreadable trees, unavailable liveness, symlinks or active descriptors are retained. This is best-effort evidence retention, not cleanup of arbitrary host logs.

Deletion goes through the same exclusive-lock, journaled core path as manual cleanup (`crates/cortex-core/src/store/retention.rs`) and rechecks closure, age and identity there. Only a closed task with a verified linked execution in COMPLETED, FAILED or CANCELLED state qualifies; open questions, unsettled attempts, running nodes, unreleased reservations, possibly live processes, loaded sessions and busy stores protect a task. A scheduled pass never forces. Dirty worktrees are retained, unmerged work needs the existing discard authorization, and only a clean Workspace-created task worktree is removed, without force. Migration backups and qualification evidence are never expired. A scheduled purge frees pages for reuse but does not run a whole-database `VACUUM`, so the database file may not shrink immediately; manual cleanup still reports reclamation. Each hourly visit now commits at most eight purges, but only a committed purge uses that budget: archives that stay protected (unmerged work, dirty checkout, busy store) are refused cheaply, up to 48 attempts or 120 seconds per visit, so they cannot crowd out an expired archive behind them. The visit prints one counts-only line to the service's stderr (`storage retention: project=… eligible= purged= refused= unmerged= more= compacted_rows= file_mb= free_mb= released_pages= incremental_vacuum=`). After compaction it returns up to 4096 free pages to the file in one short transaction when the database was created with `auto_vacuum=INCREMENTAL`. A database created from now on is created that way; an existing store keeps `auto_vacuum=NONE` (the line then shows `incremental_vacuum=false` and its `free_mb`) until the owner's one-time `purge-unbound` run below rewrites it (`PRAGMA auto_vacuum=INCREMENTAL; VACUUM`, a header setting, not a format change). The hourly pass also hands freed heap pages back to the operating system (`malloc_trim`), and removes up to 128 diagnostic entries per pass (up to 64 MiB).

## Closed-task activity compaction

A worker streams thousands of `progress` events (`kind=worker_activity`) per attempt: thought chunks, usage updates and every intermediate state of a tool call. On a measured 4.2 GB store they were 788,000 rows and 1.2 GB of payload, about 36% of the database. The Workspace service's hourly retention pass (see [automatic Workspace retention](#automatic-workspace-retention)) therefore compacts them for closed tasks (`Store::compact_closed_task_activity`, `crates/cortex-core/src/store/compaction.rs`).

- **Which tasks.** `runtime_tasks.state` COMPLETED, FAILED or CANCELLED with `updated_at` older than 7 days, no unreleased reservation, no running node and no live process (the same `quiet` check that guards deletion), re-checked inside every write transaction. Open, waiting, paused and recovering tasks, and anything newer, are never touched.
- **What is removed.** Only `progress` rows of `worker_activity` whose `tool_kind` the worker panel never displays (thought chunks, usage updates, mode/config/command/session updates, turn markers, wait notifications), and rows in `pending` or `in_progress` state whose `activity_ref` has a later `completed` or `failed` row. The newest 200 `progress` events of the task stay.
- **What stays.** Every other event type (delegation, assignment, worker result and question, user message, decisions), every other `progress` kind, all terminal tool states, an unfinished tool call's only state, and all rows of other tables (receipts, results, reports, state events, transcripts).
- **Summary.** One `progress` event per task, `dedup_key` `activity_compaction`, `kind` `activity_compacted`, keeps the removed row and payload-byte counts, the policy version and the newest event id covered. A task whose marker already covers its newest event is skipped without scanning.
- **How it runs.** Batches of 2,000 rows, each its own `BEGIN IMMEDIATE` transaction under the shared access lock (a busy store skips the pass, nothing waits), 100 ms apart, at most 200 batches or 20 s per pass, and no pass when the one-minute load average per CPU is above 0.5. It resumes at the next hourly pass. It publishes no Workspace invalidation: nothing a client shows changes for a closed task. No schema or format change; it needs no migration.
- **Space.** Deleted pages go to the SQLite free list and are reused by later writes, so the file stops growing but does not shrink by itself: databases created so far have `auto_vacuum=NONE`. If a store was created with `auto_vacuum=INCREMENTAL`, the pass runs `PRAGMA incremental_vacuum(4000)` after deleting. Returning the space of an existing store requires a one-off `VACUUM` (offline or by the manual cleanup), and switching it to incremental vacuum requires `PRAGMA auto_vacuum=INCREMENTAL` followed by a `VACUUM`; both rewrite the whole file under the exclusive lock and are not run automatically. On a private copy of the 4.2 GB store the pass removed 439,073 of 788,224 progress rows (255 MB of payload, 589 MB of free pages with their indexes) and a following `VACUUM` brought the file to 3.49 GB.

## Tasks without a Workspace binding

Runtime tasks that no Workspace task is bound to (`workspace_executions.runtime_task_id`), such as tasks left by earlier hosts, are not covered by archive retention. The owner removes them with the local administration command (no MCP entry point; stop the service first: `--confirm` refuses with `service_running` while another process holds a writable connection to the store):

```
cortex-owner-tools project-stores purge-unbound (--all | PROJECT_ROOT) --dry-run [--channel release|dev]
cortex-owner-tools project-stores purge-unbound (--all | PROJECT_ROOT) --confirm [--channel release|dev]
```

`--dry-run` prints one JSON line per project with candidates by runtime state and the retained tasks with the reason, and changes nothing; it opens each store read-only and works while the service runs. A project's store is resolved as the service resolves it, so a store still in its checkout (before the activation that moves it) and a relocated home store are both found; `--all` covers every project in the channel's `projects.json` plus every relocated home store, and a project whose store cannot be opened prints `error` and `detail`. `--channel` selects the stores of the other channel from the same build. `--confirm` deletes each candidate with every dependent row and private file through the same dependency list as the archived-task purge, eight tasks per exclusive-lock acquisition, then rewrites the database once (it refuses with `insufficient_space` when the free disk is smaller than the database). A Workspace-bound task is never selected. A task is kept and reported when it was active within the last hour, has a live process of the current boot, a retained worktree record or unintegrated work (`assignment_worktree_unintegrated`, `assignment_worktree_retained_checkout`, `worktree_retained`). Git worktrees are never removed by this command.

## Explicit task retention

Old non-archived tasks are removed from the Workspace (Settings > Storage and archive > Clear old tasks: days or UTC date, exact preview, then delete) or, for tasks no Workspace task is bound to, with `cortex-owner-tools project-stores purge-unbound` (see [tasks without a Workspace binding](#tasks-without-a-workspace-binding)). The Workspace service also runs [automatic retention](#automatic-workspace-retention).

# Storage and recovery

## Where the database lives and how it moves

Each logical project has one private store per channel. Linked worktrees
resolve to the same main project root for storage only. In Workspace, a
registration still identifies its exact canonical checkout. Drafts, execution
bindings and review actions are scoped to that registration; sharing history
storage does not let a sibling checkout open or change its tasks. New tasks in a
linked checkout retain its exact path and a verified store binding in an
additive format-12 table. An unavailable checkout does not invalidate the main
checkout's history or move the linked tasks. Older builds that only understand
main-root task records refuse such a populated store rather than retargeting
its tasks. By default release keeps the store beside
`$XDG_STATE_HOME/cortex/projects/<key>/.cortex/cortex.sqlite3`, with
`~/.local/state` as the default XDG state root. Workspace Dev uses
`$XDG_STATE_HOME/cortex-workspace-dev/state/cortex/projects/<key>/.cortex-dev/cortex.sqlite3`
with the default Dev service configuration. An extracted Dev run supplies its
own isolated state root. The runtime derives `<key>` from the sanitized
canonical project basename and the first 32 hexadecimal characters of the
SHA-256 of the canonical project path. There is a separate directory for each
project, and Dev opens only its own channel. The role of `cortex.sqlite3`
depends on the [storage format](#workspace-format-13).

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
the project, channel and store identity to the home store. It carries no
task history. The same project directories can also hold channel ownership
files. Published Markdown, drafts, and the newest-first `pipeline.md` live in
the home store beside its journals. Back up the channel's projects directory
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
| `Initialize` | Validates the home binding or handles an eligible old project-local store | Creates a fresh format-12 store or upgrades format 11 to 12, and installs missing format-12 schema and indexes. Workspace activation also converts the data to format 13. Initializing a format-13 generation enables numbered activity slots |
| `RuntimeValidate`, `LiveReadOnly` | Validates the home binding or reads supported legacy layout | No relocation, migration or schema repair. Opens a disposable disk-backed format-13 projection or reads committed format-12 SQLite data. Normal SQLite sidecar housekeeping is allowed |
| `InspectImmutable` | Validates the existing binding and reads a checkpointed store under the access lock | Opens a disposable format-13 projection when needed. No creation, migration, checkpoints or repairs in the durable store |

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

The channel's state root is the normal location for project history. Whenever
the Workspace service activates a project (at service start for a project that
was active, otherwise on first open) it opens the store for writing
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
This validation-only mode takes the ordinary shared access lock and reads committed
state alongside other runtime connections. It never migrates,
repairs schema or backfills rows, and retains the same format-11 migration-required
and format-10/unknown rejection rules. It permits normal SQLite WAL/SHM creation
and checkpoint housekeeping, so it is not a non-mutating inspection surface.
Exclusive maintenance still fences these shared opens; it is not bypassed.

Local Code's **Edit** action uses the shared runtime open and an ordinary store write
when the file-lease schema is installed. Live read snapshots can continue during
lease acquisition. A missing store, a format-11 migration, or a wholly absent
lease schema group still requires the exclusive initialization path. A partial
lease schema is refused. A conflicting writer or exclusive storage operation can
still block an edit, and reading a file never initializes storage.

The store records task and requirement revisions, assignments, attempts,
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

Each project executor has one transaction writer, 128 ordinary queue slots
and eight reserved owner slots. Display work has a queue per task. The writer
takes up to 16 display operations in rotation and stops at an ordered barrier.
After eight consecutive queued drafts, active prompts or acknowledged
steering replies, the writer attempts to publish due text ranges and
processes one eligible display batch up to the last dispatched ticket,
stopping before the oldest waiting reply.
This also applies while the request queue stays busy. It skips unfinished
appends on unrelated tasks. Sprint planning, release qualification and existing-task
transactions retain their ordering fences.
Before enqueueing a draft, the service resolves nonempty attachment lists. It
reads the applicable project profile and pins the draft's profile in one blocking
operation. An explicit draft profile takes precedence. Reading the project
profile leaves legacy attachment migration to the product reader.
A full owner reserve is refused before enqueue (`owner_queue_busy`); ordinary
submissions fail promptly with `busy` unless their caller explicitly uses the
two-second ordinary admission wait. Neither rule sets a commit deadline: an
in-flight job or another store writer can still delay publication.

Each project admits up to eight active-task settings changes. The service
orders them by execution and reads the request receipt and current execution
binding together. Different executions can prepare model routes concurrently.
Before saving a change the writer checks the owner and session again.

A text-only message eligible for delivery at an active steering boundary
can bypass the general execution-control lock. In the ordered path the
writer publishes earlier display rows for that execution before assigning a
transcript sequence. Within the eight-command burst limit, a prompt with
a resolved execution can pass unrelated live appends even when all four
append slots are occupied. It waits for the target task's own append and
discards its cached sequence before writing. An earlier ordered control
or an unresolved execution still requires the full display flush.
During a qualifying writer batch the service can
acknowledge a [pending owner command](#pending-owner-commands) before the
writer applies it. Delivery wakes after the committed message is confirmed.
A busy machine lock can still delay preflight by up to 500 ms before the
service returns `machine_busy`.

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

## Workspace format 13

The Workspace executor converts a project on writable activation. An eligible
checkout-local store is relocated as part of opening the project. Format 11
first upgrades to 12. Direct Core initialization still creates format 12 and
can open an existing store of either format.

The live `cortex.sqlite3` in format 13 retains the location binding, migration
history and selected generation. Task state, runtime events, receipts, outbox
rows and report catalogue metadata live in the selected
`file-state/<generation>/`. The `transactions.jsonl` file holds the
snapshot and the ordered inline or segment-backed deltas. Numbered slot files
can extend this committed prefix in the same generation. Reports and pipeline editions
keep their existing Markdown files. Session journals and large outputs remain
separate files referenced by the state log.

The fenced conversion creates a private verified format-12 backup for a
populated store. It checks existing journal references, moves eligible inline
conversation bodies to session files, and replays the new snapshot into a fresh
projection to verify row equality and foreign keys. Only then does a SQLite
transaction publish the generation selector and remove the old data tables.
The cutover reclaims the old pages and truncates the WAL after that commit.
An initializing open resumes interrupted reclamation under exclusive store
locks.
See [format migration](format-migration.md#workspace-cutover-to-format-13).

Each generation begins with a snapshot followed by ordered transaction
records. The ordinary writer takes exclusive `.file-state.lock`, syncs the
transaction group, then publishes and syncs a replacement `head`. The head
identifies the committed byte range in `transactions.jsonl`, sequence and
SHA-256 chain digest. A head with `"slots": true` also enables a virtual tail
of consecutive `slot-<20-digit sequence>` files in the same generation.
Each slot contains the exact bytes of the next JSONL transaction line and
continues the same hash chain. Readers verify the file prefix through the
head and replay the contiguous slot tail in sequence. An incomplete append
beyond the head's byte range is ignored and can be truncated on a later
write. A missing or corrupt committed range fails closed.

Under exclusive access, the ordinary writer appends the slot tail to
`transactions.jsonl` byte for byte before appending new deltas. It removes
absorbed slots after the replacement head is durable. Readers ignore slot
names at or below the sequence recorded in the head. A reader whose pinned
slot has meanwhile been absorbed can read the same record at its logical
offset in `transactions.jsonl`. If directory sync fails
after a head or slot becomes visible, reconcile the recorded outcome before
retrying.

When Core can attribute the whole delta to one runtime task, it writes the
delta to `task-<sha256(task_id)>.jsonl` in the same generation. The global
transaction record carries its offset, byte length and digest. For a mixed
transaction, Core groups the final rows by task and writes each group to
its own segment. Before a runtime binding exists, draft descriptions and
options use the hash of `workspace-draft:<workspace_task_id>`. The shared
record retains touched keys, sequence counters, project metadata and rows
without an identifiable owner. Replay removes all touched keys before
inserting task rows so unique values can move between tasks. Earlier
inline records and the generation snapshot remain readable. One writer
group can include several task segments. Their bytes sync before the
shared head publishes, and all deltas in the group share that commit point.
Replay checks each referenced range and reconstructs the committed end of
each segment in global transaction order. A later append can discard
unreferenced suffix bytes. Store backups must include the task segments and
slot files.

An external writer holding the file lock can delay the first competing write
on a connection for about two seconds. If that wait expires, subsequent writes
on the connection try the lock immediately and return `busy` before starting
their transaction while it remains held. A successful acquisition restores
normal waiting. This bound applies only to lock acquisition, not to an
in-progress transaction, disk sync or migration. The lock and head protect
global ordering across tasks. A delayed segment sync or a transactional
history flush can still hold up other state publications.

Core connections in one process share a disposable SQLite projection and its
companion `history.index` file per store. They live under
`$XDG_CACHE_HOME/cortex-scratch/file-state` (default
`~/.cache/cortex-scratch/file-state`). The writer and four readers use separate
connections with a 1 MiB page cache target each. The process rebuilds the
projection from the transaction log on first open and applies committed
changes as needed. The last connection releases the cache. A subsequent
open can remove abandoned caches for the same store after a crash.
During local publication, readers can use the previous committed projection
while the files sync. Each SQL snapshot supplies its own history roots, so a
reader can continue through the immutable index records after a writer
appends new records. Subsequent snapshots pick up the new roots when the
projection commits.
Board, task and worker reads validate the checkout marker, store
identity and project binding without rebuilding the history on every poll. Replay
applies recorded row changes and preserves sequence counters without running
application triggers a second time. Cold opening and generation replacement
require replay from the snapshot. Replay reads the snapshot row by row with
a 64 KiB input buffer. The first, unpublished history replay also uses up to
128 write-combining pages of 4 KiB each. Core flushes and releases that cache
before exposing the index to readers. Peak memory also depends on individual row sizes,
queries, concurrent operations and pending changes. Startup time and cache
disk space depend on the retained state. A normal writer group can serialize
up to 128 MiB of deltas in total. The initial or replacement snapshot
can exceed that limit. Purge can require space for both generations while
verifying and publishing the replacement.

The store files and migration backups contain plaintext private data.
Checksums detect corruption. They cannot authenticate the store against an
actor who can rewrite its files. Back up the complete project store with the
service stopped, including the selector, the selected generation, referenced
journals, pending owner commands and published files. A standalone SQLite copy
cannot restore format-13 history.

## Conversation journals

Format 13 persists logical `host_transcript` and `host_updates` rows in the
state log. Its SQL projection exposes those names as views over virtual tables
that read `history.index`. The transient `history_roots` table selects the root
for each view in the caller's SQL snapshot. Live edits append immutable index
records and update the roots in the same SQL transaction as other projected
rows. A statement or savepoint rollback restores the old roots and their
change-capture marks, leaving any newly appended records unreachable from that
snapshot. A cold rebuild replays the logical rows into a fresh index file.
Roots and index offsets are local to the projection.

Eligible transactional
user and assistant messages, tool inputs and outputs, and result snapshots
are stored in `history-jsonl/<sha256(session_id)>.jsonl`.
Each line records the session, sequence, kind and exact body string. The index
retains a byte range, checksum and the fields needed for tool, lifecycle and
result lookups. A session can contain several workers. State transitions,
permissions, task goals, runtime evidence and the outbox remain transactional
store records. Some of those records independently contain text also shown in
the conversation. Existing large command logs and Markdown reports keep their
own file formats.

A pending text fragment can join the preceding fragment of the same message
even when other tasks stream in between. An intervening update in the same
task, a different message, an ordinary write or a turn boundary ends the group.
The native history producers use 512 shared admission permits per executor
for streamed text and tool updates. A producer awaits a permit when all
are in use, without blocking a thread. This is separate from the owner
reserve. A coalesced fragment returns its spare permit, and processing an
admitted operation releases its permit before shared commit. File I/O,
writer ordering and commit can still delay history or owner publication.
The coordinator page skips worker calls by their indexed identity before
loading bodies. A read transaction reuses up to eight validated journal handles.

In format 13, new coordinator-to-coordinator messages keep their bodies in
private `history-jsonl/peer-<sha256(message_id)>.jsonl` files. The peer index
retains the message identity and a checksummed reference. Inbox pages and
prompt handoff read the selected bodies. Format-12 activation moves legacy
peer bodies to those files, and older format-13 inline entries remain readable.
Purging either endpoint removes the corresponding committed peer body after
the index deletion is durable.

The writer checks the session and sequence for an independent assistant
message in a read snapshot. After closing that snapshot, Workspace can run up
to four append jobs concurrently, with one active job per task. The writer
collects completed jobs separately. A slow append keeps its own slot and
holds later display work for that task. Other eligible text jobs can use
the free slots, and their finished ranges can publish while the slow
append is still running. All index commits still use the project writer.
While a reply waits for its task's earlier append, the writer can serve a
different task's steering reply, prompt or channel receipt, or save a
standalone draft. Waiting requests retain their queue slots. The writer
preserves order within each task and stops at the first shared operation,
unresolved execution or ordered display change.
While a reply waits, each append poll also checks for due display work
submitted before the oldest waiting reply. A tool update can therefore
publish even when its task sends no further requests.
Each stream name hashes the bytes of
`agent_message`, a zero byte and the session ID. Each complete line includes
its message ID, timestamp and checksum. A continuation also records its byte
offset relative to the first line. One index entry covers the complete range,
including its LF delimiters. A range rotates at 128 records or before the
JSON-escaped text would exceed 32 KiB. Large identifiers use single records.
Published ranges never grow, so a saved cursor keeps its original meaning.

After an idle interval the first group is due immediately. During continuous
streaming, a group can collect index updates for up to 120 ms before the
first publication attempt. When appends are still running, the writer
checks for finished jobs on a 10 ms polling interval. The writer tries to publish without waiting for the format-13
file writer lock or a format-12 SQLite transaction. If another writer has the
lock, it retries admission after 40 ms. Meanwhile
additional text for the same streams can sync to disk. RAM holds the checked
targets, next positions and range digests. The scheduler lease and shared
access lock protect reuse. After publication the writer can reuse the binding
for 120 ms while waiting for the next group. The independent append path
selects live text ahead of the next ordering barrier and preserves each
task's queue. While appends are running, queued tool updates for tasks
with no unfinished text range can commit in separate display batches,
even when all four append slots are full. A tool update invalidates the
cached sequence for its task. Mixed batches with ordered display work use
the transactional path after publishing earlier live ranges. Ordered barriers and shutdown
can wait for outstanding appends and their shared publication. A failed
transaction after admission stops the writer. Only committed index changes
notify history readers.

Queued fragments in RAM can still be lost on a crash. With the scheduler lease
held, opening the executor or retaking a shared lease checks the last indexed
stream line in each existing stream file. Recovery reindexes complete,
contiguous lines, truncates an unterminated suffix and refuses conflicting
sequences or corrupt complete records. A missing file fails on reference read.
A failed stream publication stops the writer until the executor reopens.

Eligible worker tool updates stage their redacted display bodies in
`history-jsonl/<sha256(session_id)>-<sha256(attempt_id)>.jsonl`.
The producer checks the binding in a read snapshot, then releases that
snapshot before waiting on the file lock or syncing. The ordered writer
revalidates the binding and final display body before publishing a reference
bound to the actual history sequence. If preparation cannot supply a matching
record, the writer tries to append the final body in the transaction.
An unpublished staged body can remain on disk without a visible history row.

When a prepared update is available for every display session, the Workspace
executor can route it through Core's task-scoped history writer. The callback
runs against a read snapshot and a private temporary `host_updates` view; its
only allowed insert is a plain history row, with at most 64 rows per capture.
The dedicated worker history connection installs and reuses its private TEMP
capture view. Core rolls back the capture transaction before flushing staged
journal data and syncing the typed `task_activity` segment. After syncing the
segment, the writer syncs a staged transaction line and atomically installs
it in the next numbered slot without replacing an existing entry. It syncs the
generation directory before acknowledging publication. If another task claims
that number first, the writer verifies the winning record and advances to the
next number in the chain. The task lock protects that task's sequence and
segment offset. The writer takes shared `.file-state.lock` against ordinary
exclusive writes. Eligible activity publishers compete for slots without a
project-wide exclusive publication lock or a SQL projection transaction
spanning the file sync. Refresh applies the resulting prefix to the SQL
projection in order. If the service cannot prepare matching references for all display sessions, it
uses the ordinary ordered display writer. Mixed display and state batches,
generic store writes and ordered boundaries retain their existing fences.

Format-13 replay recognizes `task_activity` as a typed record and applies it
through the same validated history projection. Readers need support for the
typed record even after its slot has been absorbed into `transactions.jsonl`.
See [format-13 compatibility](format-migration.md#workspace-cutover-to-format-13).

If the worker already holds the attempt file, the transaction writer uses
one alternate journal per session and attempt. Its name keeps the session
hash and replaces the attempt hash with SHA-256 of byte `ff`, ASCII
`transaction`, a zero byte and the UTF-8 attempt ID. Producers hash only
UTF-8 IDs and cannot select this journal. Only an active transaction batch
can append to it. The format-13 writer fence or format-12 immediate
transaction serializes these appends without a second worker lock. The
writer still waits for the alternate journal to sync before commit. This
avoids waiting on a busy producer file, but slow storage can delay commit.

The worker reference records `stream: "transaction"` for this path.
Readers verify the same checksum, session, sequence and attempt as for
ordinary transactional updates. Older readers that reject unknown
reference fields cannot read these rows. Back up the entire journal
directory. Purge matches both files by the session hash, including files
with unpublished lines.

Dependent rows and acknowledged steering replies use the transactional
journal. Its writer groups the lines of each
session within a transaction. Up to four streams flush concurrently before
the state commit. The shared writer still
orders the index updates and waits for those flushes. The writer can read its
own staged lines. Other connections see only committed references. On failure,
unreferenced bytes are ignored. A torn final line is separated from the next
append. Within a read snapshot, the cache holds up to 512 verified bodies or
1 MiB, whichever limit is reached first. Changed file metadata invalidates a
hit.

Workspace format-13 activation moves eligible inline bodies during cutover.
Executors that stay on format 12 can migrate bodies in the background in batches
of up to 64 per session, saving the cursor with the replacements. Both formats
accept a mix of inline and referenced bodies. Legacy malformed updates,
non-object updates and records exceeding 16 MiB after JSON encoding remain inline.
A purge removes the session files after the deletion commits. Format 13
records their identities before switching generations so an initializing
open can finish interrupted cleanup.

Older builds that only understand inline format-12 data cannot interpret the
new references. A compatible pre-upgrade copy includes its own journals if
the older store already used them.

## Commit durability

The writer can group up to 64 already queued ordinary write bodies
(`StoreExecutor::write`) in one SQL transaction. It stops taking new bodies
after 2 ms and starts a lone write without waiting for companions. Each body
runs in its own savepoint. A failing body rolls back without rolling back
the other bodies. Replies follow the shared commit, in submission order.
In format 12 the SQLite commit is authoritative. In format 13 the synced
head commits the group and the SQL commit updates the disposable projection.
If the group commit returns an error, each otherwise successful body gets
that error. An error after head replacement requires outcome reconciliation.
Jobs that manage their own transactions (publications and owner jobs) are never
grouped. They end the group and run alone. Ordinary jobs retain FIFO order.
Workspace has a separate display queue per active task. A batch takes up to 16
display operations in round-robin order. Within each task they keep submission
order. Unscoped writes remain barriers, and a turn settlement still waits for
preceding display operations. A new standalone draft can proceed between batches.
Native permission requests, automatic allowances and final decision receipts
wait for prior display operations of their own task. The writer authenticates the
channel inside the receipt transaction and returns the decision after commit.
An owner prompt follows its task's earlier messages and updates.
Project-wide changes retain their submission order.

Read-only document tools (`read_report`, `read_draft`, `list_reports`,
`tools_discover`) run on the reader pool against committed store snapshots and
never queue behind the writer lane. A reader-pool store refuses every write with
`storage_read_lane`. A same-task read that needs crash reconciliation is repeated
whole on the writer. Background report reads use the exact committed edition and
leave publication recovery to the writer. The `REPORT_PAGE_READ` receipt of a report page is submitted to
the writer without waiting for it, so the reply does not wait for its commit. It is
an ordinary grouped write, ordered before every later write
of the same process, including the review result that relies on it. If that write
fails, the review gate still finds the report unread and asks for it again. An
oversized reply still uses the writer to store its deferred body.

Format 13 syncs the published transaction records for display indexes and
authoritative writes alike. Format 12 defaults to `synchronous=FULL`. In
format 12, standalone batches of replayable message
indexes or generic `StoreExecutor::write_deferred` operations use
`synchronous=NORMAL`. Batches containing transactional native display rows
use FULL so that a later stream record cannot depend on a lost sequence.
The first fragment after 40 ms of stream inactivity is due for file processing
immediately. A continuing stream batches in RAM for up to 40 ms, with earlier
flushes at 64 queued operations, before an ordered publication or an existing-task change,
or at shutdown. The separate index interval is described under
[conversation journals](#conversation-journals). Work already on the writer
lane can extend the queue wait.

In format-12 WAL mode a NORMAL commit need not sync the log. The connection returns to
FULL before the next write. A subsequent FULL commit makes every earlier
relaxed commit durable together with its own. A power loss or operating-system
crash can lose recent relaxed rows. Recovery restores stream indexes from
the synced records. State transitions, results, owner actions and deferred
rows that commit in the same group as such a write use FULL.

In format 12, the read-coverage receipt of a `project_read` (the
`native_file_read` row of `runtime_requests`) also commits with `synchronous=NORMAL` (`Store::write_relaxed`)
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

For a reviewer's `result_submit`, a reader captures the recorded review
binding and packet. After that snapshot closes, a separate worker hashes the
bound files and prepares any replacement packet, including Git line ranges.
The writer checks the recorded inputs, checkout directory and file identities
before publication and again when recording the verdict. If those checks
fail, it refuses the stale submission. A rebind and its refreshed packet
commit together. The [review coverage rules](../features/orchestration/index.md#review-of-the-tasks-own-changes)
describe the preparation limits.

## Pending owner commands

Eligible standalone drafts and plain steering messages can be recorded in
private, checksummed files under `owner-commands/`. Names use
`draft-<digest>.json` or `prompt-<digest>.json`, with the digest covering the
project, actor, optional execution and request ID. The record also binds
the checkout. The service syncs the
command file and its directory before acknowledging it. A retry with the same
identity can return the recorded receipt. Conflicting content is refused.

Independent admission uses the reader pool and the reserved owner slots
during an eligible display batch or an in-flight SQL batch once the writer
has identified the runtime tasks it touches. If the format-13 writer lock
blocks a task-scoped display batch before its SQL transaction starts, the
writer retains those display rows and keeps the admission window open while
retrying the lock. A compatible owner command can persist during the wait.
Closing the executor ends the lock retries. When a steering message or
acknowledged reply waits for its task's earlier text and tool rows, the
writer reserves that task and other live streams. Independent drafts and
messages for unrelated tasks can persist while the writer waits. The
reply transaction authenticates the channel and checks the task again.
An earlier queued control, a dispatched operation of unknown scope,
unscoped or unresolved changes, or queued or in-flight work for the
target task sends the command through the usual ordered path. Once an
independent prompt reserves its target, writer triggers fence later
mutations of that task in the current group. The file receipt
acknowledges the durable intent. Publication of the task state still needs
the project writer.

When a sprint link names a pending draft, the service waits for that
draft's committed row before taking a link slot or the machine lock.
Other tasks can use those slots during the wait. The link still checks
the task's current execution and checkout in its own transaction.

The project writer applies pending commands for the same checkout in order
after a successful group or at startup under the project lease. It removes each
file after durable, idempotent materialization. A steering intent retains the original owner epoch
and runtime binding. The writer rechecks those and the active boundary before
committing the owner message, transcript and replay data together. It moves a
stale steering intent to `stale-prompt-<digest>.json` without starting or
reopening the task. Board reads can show a pending
draft before the writer applies it.

## Rust Core storage domain

`crates/cortex-core` owns the Rust runtime's storage. It recognizes SQLite
application ID 1129467218 and serves both format-12 WAL stores and
[format-13 file-backed state](#workspace-format-13). Project/channel resolution
selects its isolated state root. Disposable tests never migrate the owner's store.

`store::documents::Publisher` combines owned file-backed drafts, immutable
reports, one newest-first `pipeline.md` per task, edition/provenance metadata,
thread-scoped request receipts, bounded catalogue/content pages and durable
publication-intent recovery. Templates are compiled into the Rust library.
The draft-write receipt records a missing ID marker as a settled refusal. A replay checks the original operation and argument digest. On startup, an active task can recover the same refusal from a matching attempt’s complete retained input and the original request digest. A clipped input or an ambiguous file replacement leaves the receipt unresolved. Acknowledging an unknown replacement preserves that uncertainty. Certification can use a subsequent result once its current review and verification have passed.

Report bodies stay in Markdown files.
`cortex_core::pipeline::sync` publishes generated editions directly under
the `runtime` principal, with the edition, provenance and receipt in one
store transaction. It uses the same durable file intent, replacing rename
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

Direct writable initialization upgrades format 11 to 12 under the exclusive access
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

`OpenMode::LiveReadOnly` is the native desktop projection mode. It projects
the committed file state in format 13 and observes committed WAL in format 12.
It installs neither durable schema nor writer hooks. Short reads take the existing shared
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

The Workspace adapter group includes `workspace_projects`, `workspace_tasks`,
`workspace_executions`, `workspace_starts`, `workspace_requests`,
`workspace_outbox_state` and `workspace_outbox`. Format 13 projects these rows
from the state log. In format 12 the group is optional, a writable initializing
open installs missing tables, and a partial group fails closed. Public
invalidation hooks are connection-local TEMP triggers. Format-13 history
view inserts emit history invalidations and edits or deletions emit history
resets. The history change, its outbox rows and the outbox watermark publish
at the same state-log commit point. Replaying a record applies its stored
outbox changes without emitting additional notifications. Format-12 writable
initialization removes previous persistent outbox hooks, while read-only
inspection leaves them untouched. See [consistency and recovery](../cortex-workspace/consistency-and-recovery.md).

A successful Core write that recorded row changes can wake the active Workspace
reader for the same logical project and channel in the same process. Each key
keeps at most one pending wake, not a list of commits. A wake itself does not
assert a new outbox row. It is separate from the SQLite hooks and
has no effect on durable ordering or the storage format. On Linux, WAL activity
in a verified format-12 home store can wake the reader for writes from other processes.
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
once and opens the format-13 writer and reader projections. An existing project-local database can require a preliminary relocation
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

The schema indexes runtime events by type, tool reference and completed command
reference, and indexes reservations by attempt. Task activity and request
lookups use their activity reference and operation indexes. Format 13 builds
the other relational indexes in the transient SQLite projection. History views
seek directly in `history.index` by row ID, by session and sequence, or by
session and tool-call or message identity. A seek across message identities,
such as the worker narration query for an `{attempt}:` prefix, returns index
entries in identity and sequence order. When a caller asks for sequence order
across that range, SQLite must sort the matching rows. A session and sequence
scan can emit sequence order directly.

In format 12 the conversation tables remain SQLite tables. Conversation
readers use `host_updates_by_call` for tool updates with valid indexed JSON,
the unique `(session_id, seq)` indexes for session ranges and
`host_transcript_by_message` for worker narration. Fresh format-12 databases
omit redundant session indexes. Existing databases retain them. See
[schema installation](../../crates/cortex-core/src/store/schema.rs)
and the [schema](../../crates/cortex-core/src/store/schema.sql).

A direct format-12 initializing open adds
missing indexes in its exclusive schema transaction and runs bounded SQLite
`PRAGMA optimize`. Format-12 read-only opens accept older stores without the
additive indexes or statistics. A missing index can make a lookup slower or
leave a historical route unconfirmed until initialization.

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

Migration, initialization and exclusive retention can hold `.access.lock`
while the service prepares or verifies the store. Owner reads use
`Store::open_waiting` with a 10-minute limit on the open and each later read.
The calling thread polls the shared lock with a growing delay of 10–250 ms.
A read that still reports `busy` leaves the Workspace client on its skeleton or
last confirmed view until a retry succeeds. Ordinary Store opens keep the
two-second wait. Manual task deletion caps the store's lock wait at two seconds
before checking eligibility and recording deletion intent. Scheduled retention
uses nonblocking admission.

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

Automatic and manual deletion share the journaled, exclusive-lock path in
`crates/cortex-core/src/store/retention.rs`. The path rechecks closure, age and
identity. A task qualifies only with a verified linked execution in COMPLETED,
FAILED or CANCELLED. Open questions, unsettled attempts, running nodes,
unreleased reservations, possibly live processes, loaded sessions and busy
stores protect it. The scheduled pass removes only clean Workspace-created
worktrees, and unmerged work requires existing discard authorization.
Migration backups and qualification evidence stay on disk.

A format-13 purge publishes a verified replacement snapshot of the remaining
state and retires the previous generation. A private intent binds both
generation IDs and the exact journal files to reclaim. If the switch was
interrupted, an initializing open checks the durable selector and validates
the selected snapshot, transaction digests and referenced task segments
under exclusive locks. A committed switch resumes retirement and journal cleanup. An
uncommitted switch discards the replacement snapshot and retains the original
generation and journals. In format 12, scheduled deletion
frees pages for reuse and can return up to 4096 pages if SQLite incremental
vacuum is enabled. On format 13, SQL page counts describe the SQLite part of
the transient projection. They exclude `history.index`, which can retain
unreachable records until a maintenance rebuild succeeds or the projection
closes. The hourly visit commits at
most eight purges, with up to 48
attempts or 120 seconds per visit, and prints counts to service stderr. The pass
calls `malloc_trim` to return freed heap pages to the operating system.

## Closed-task activity compaction

A worker streams thousands of `progress` events (`kind=worker_activity`) per attempt: thought chunks, usage updates and every intermediate state of a tool call. On a measured 4.2 GB store they were 788,000 rows and 1.2 GB of payload, about 36% of the database. The Workspace service's hourly retention pass (see [automatic Workspace retention](#automatic-workspace-retention)) therefore compacts them for closed tasks (`Store::compact_closed_task_activity`, `crates/cortex-core/src/store/compaction.rs`).

- **Which tasks.** `runtime_tasks.state` COMPLETED, FAILED or CANCELLED with `updated_at` older than 7 days, no unreleased reservation, no running node and no live process (the same `quiet` check that guards deletion), re-checked inside every write transaction. Open, waiting, paused and recovering tasks, and anything newer, are never touched.
- **What is removed.** Only `progress` rows of `worker_activity` whose `tool_kind` the worker panel never displays (thought chunks, usage updates, mode/config/command/session updates, turn markers, wait notifications), and rows in `pending` or `in_progress` state whose `activity_ref` has a later `completed` or `failed` row. The newest 200 `progress` events of the task stay.
- **What stays.** Every other event type (delegation, assignment, worker result and question, user message, decisions), every other `progress` kind, all terminal tool states, an unfinished tool call's only state, and all rows of other tables (receipts, results, reports, state events, transcripts).
- **Summary.** One `progress` event per task, `dedup_key` `activity_compaction`, `kind` `activity_compacted`, keeps the removed row and payload-byte counts, the policy version and the newest event id covered. A task whose marker already covers its newest event is skipped without scanning.
- **How it runs.** Batches of 2,000 rows, each its own `BEGIN IMMEDIATE` transaction under the shared access lock (a busy store skips the pass, nothing waits), 100 ms apart, at most 200 batches or 20 s per pass, and no pass when the one-minute load average per CPU is above 0.5. It resumes at the next hourly pass. It publishes no Workspace invalidation: nothing a client shows changes for a closed task. No schema or format change; it needs no migration.
- **Space.** In format 13, activity compaction appends the deletion records. Earlier generations and transaction records hold the old bytes until a purge replaces the generation. In format 12, SQLite reuses freed pages or returns them incrementally if enabled. A full `VACUUM` can reclaim pages in an existing format-12 database under the exclusive lock.

The format-13 maintenance pass also uses any remaining compaction budget to
reclaim unreachable records in the disposable conversation index. It attempts
a rebuild once the index has grown by at least 64 MiB from its compact size
and is at least twice that size. The rebuild copies both history views from
pinned immutable roots into a second private file and checks the flushed rows
against the source, including row IDs and typed values. The cache alternates
between `history.index` and `history.alternate`. The copy releases the SQL
read transaction and access lock before walking the index. The final swap
requires a smaller replacement, an idle store, the same committed generation
and log position, and unchanged history roots. A busy store, changed source
or expired budget leaves the current index in use. The swap updates only the
disposable projection and emits no outbox event.

## Tasks without a Workspace binding

Runtime tasks that no Workspace task is bound to (`workspace_executions.runtime_task_id`), such as tasks left by earlier hosts, are not covered by archive retention. The owner removes them with the local administration command (no MCP entry point; stop the service first: `--confirm` refuses with `service_running` while another process holds a writable connection to the store):

```
cortex-owner-tools project-stores purge-unbound (--all | PROJECT_ROOT) --dry-run [--channel release|dev]
cortex-owner-tools project-stores purge-unbound (--all | PROJECT_ROOT) --confirm [--channel release|dev]
```

`--dry-run` opens stores read-only and prints one JSON line per project with
candidate states and retention reasons. It works while the service runs.
`--all` covers the channel's registered projects and relocated home stores.
A refused open prints `error` and `detail`. `--channel` can select either
channel from the same build.

`--confirm` removes eligible rows and their private files under the same
dependency rules as an archive purge, up to eight tasks per exclusive-lock
acquisition. Format 13 publishes verified replacement generations. Format 12
rewrites the database once if there is sufficient free space. The command keeps
Workspace-bound tasks and tasks active within the last hour, with live
current-boot processes, retained worktree records or unintegrated work. Git
worktrees remain available.

## Explicit task retention

Old non-archived tasks are removed from the Workspace (Settings > Storage and archive > Clear old tasks: days or UTC date, exact preview, then delete) or, for tasks no Workspace task is bound to, with `cortex-owner-tools project-stores purge-unbound` (see [tasks without a Workspace binding](#tasks-without-a-workspace-binding)). The Workspace service also runs [automatic retention](#automatic-workspace-retention).

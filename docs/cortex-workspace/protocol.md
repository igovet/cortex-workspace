# Public contract and events

**Status: planned product contract. The local desktop slice in the last section is built; each operation is advertised only when its implementation is wired, and the no-paid checks are listed in [verification](../project/verification.md).**

Planned adapter: negotiate protocol version and capability set; return typed project/task/execution/decision/result summaries and explicit unknowns. Commands identify project, actor/device, operation, request ID, expected entity version and owner epoch where relevant. The server checks authorization, version and state before changing anything. A matching request ID and payload returns the original receipt; reuse with different payload is rejected. Concurrent distinct decisions permit one winner; stale, expired or revoked operations fail explicitly.

A snapshot and cursor must share an atomic consistency boundary. A public project outbox emits monotonically ordered events; replay from a retained cursor, deduplicate, detect gaps and resnapshot if retention expires. Bounded history and fan-out must not silently drop state. Unsupported generic ACP features remain unavailable; never infer verification from conversation text. External side effects such as Git push require an explicit unknown-outcome state and reconciliation, not automatic replay.

## Native desktop read API

The service advertises `native.query` separately from the retained wire-1 ACP
adapter. Its typed envelope uses native major 2 / mapping 2. Implemented reads are
`tasks.page`, `project.snapshot`, `tasks.get`, `tasks.state`, `tasks.description`,
`history.page`, `history.earlier`, `history.tail`, `history.pageCompact`, `history.tailCompact` and `history.step`;
`native.board` additionally advertises the typed `tasks.board` batch, with up to
1,000 tasks in one read transaction and a 768 KiB reply ceiling. It refuses
oversized boards rather than truncating sprint membership. The native
`machine.call` operation `product.board` reads saved owner overlays and sprint
membership without waiting for worker/history or repository enrichment;
other typed queries return `unsupported_operation`. Mutations are not dispatched
through this method. Read replies carry generation, project identity, version,
public high watermark and a discriminated board/tasks/task/state/task_description/history value.

When the service advertises `native.board.snapshot`, send the same
`tasks.board` envelope and project target to that method. Its reply contains
`projection` (the unchanged typed board) and `boardProduct` (the saved
`product.board` fields). The service reads both at the same project watermark
and resolves any staged sprint publication against that transaction's receipt.
The board keeps its 768 KiB projection ceiling, and the combined reply must fit
the service frame. Older clients and services can use the separate reads.

If a task projection would exceed its 58,000-byte row budget, it keeps
`description` empty and reports `description_unavailable:page_limit` in its
warnings. It can include a separate display-only `descriptionPreview` of up to
160 UTF-8 bytes. `tasks.description` takes the same `{id}` target as `tasks.get`
and returns `{taskId, version, description}` for one task in the registered
project. It returns the complete saved text with its version from one snapshot,
up to 500,000 characters, with a separate reply budget of 3,065,536 bytes to
allow for JSON escaping. Do not copy this result into a board, page or delta or
use a preview as edit input. A client with an older service can still show the
bounded projection but cannot edit an omitted description.

Task pages contain at most 50 items and history pages at most 100 consumed source
rows, bounded to 64 KiB replies. History is task/session-bound and allowlists user
and coordinator text, plans, selected tool display fields and recorded worker
dispatches. A dispatch carries the exact worker and attempt identities in
`workerDispatch` on a system row at its retained sequence and recorded time.
Wire 1.28 adds the `interrupted` outcome and optional `terminalReason` to this row. Only a recorded outcome for the same attempt qualifies.
The first unowned command start of a runtime verification run carries its run
identity in `verificationStart` at that command's recorded time.
A coordinator message can carry `questionContextSequence` when the service can bind its complete text to a question on the same recorded turn. The client presents that context before the question. A settled card displays the owner’s answer after coordinator messages already recorded before that answer, including messages read before the service could associate a turn with the question. Paging and replay use the original row sequence.
The same row returns through forward, backward and replay reads. Older history
without a retained dispatch row is still readable. Worker details are read
separately by their assignment, with bounded activity pages, reported checks
and a report reference. Pass `workerSummaryOnly: true` to `product.facts` to
skip worker activity pages in the bundled roster. A projected worker marks
this with `activityDeferred: true`, an empty `activity` list and no
`activityCursor`. The roster still carries status, timing, route, and the
check summary used by task-level status. To load activity, call `workers`
with `taskIds`, `workerId`, and the recorded `runtimeAttemptId`; omit
`cursor` for the newest page and pass the returned `activityCursor` for
earlier pages. Existing callers without the opt-in still receive activity in
the bundled roster.

The native client requests `workerSummaryWithEdits: true` on task-scoped
`product.facts` reads. This also defers activity and keeps each worker
result's `edits` in first-write order, with added and deleted line totals
per path for that assignment and attempt. Older services ignore this field
and return the full roster with the same edit totals.

To read plan progress without node detail, pass `planSummaryOnly: true` to
`product.facts`. The summary contains `revision`, `version`, `done` and `total`.
Read the plan with `workers` for the same project and `{taskId, planDetail: true}`.
A valid task without any plan steps returns null. Unknown or out-of-project
tasks are refused. The service also includes detail in `workerPlan` for clients
that omit the summary flag.

The plan shows completed steps across the task's lifetime alongside current
work, including review and corrections. A retained completion counts once and
keeps its original `workerId` and `reportId` when available. `completed` describes
the recorded step even if its worker is outside the roster window. A correction
can name earlier steps in `repairOf` and explain the change in `reason`.
Clients resolve these references against the returned `nodes` by `id`.

The newest 32 changes appear in `history`, each with `id`, `reason`, `removed`
and `added`. Each `removed` label uses the first 160 characters of the step
objective immediately before the change, with an ellipsis for longer text.
If that objective is missing or ambiguous, the label keeps the recorded step
ID. The `added` IDs link to visible steps.
When `historyMore` is true, repeat the same detail request with
the returned `historyCursor`. The next page contains changes strictly older
than that cursor. Each page carries the same plan steps while `version` is
unchanged. Discard cached pages when the disclosure closes or the plan changes.

For a compact verification projection, pass `verificationSummaryOnly: true` to
`product.facts` or `product.read`. Each selected task's `verificationRuns` contains
`runId`, `count`, `at` and `state`; `runId: null` groups older commands without a
recorded run ID. The aggregate state uses failed, stopped, running, passed priority.
The existing update/read path recomputes these summaries as command events change.
The opt-in omits `verificationCommands`; without it the old field remains for
existing clients. To read a run, call `workers` for the same project with
`{ "taskId": "...", "verificationRun": { "runId": "..." }, "cursor": null }`.
Use `runId: null` for the legacy group. The result is `{commands, nextCursor}`;
follow the returned cursor until null. Pages contain at most 50 commands in
recorded start order. An unknown run is refused as `verification_run_not_found`;
an unknown or foreign task is refused as `invalid_task`. A client should discard
run pages on collapse and refresh an open run after a summary update. Thoughts, read bodies, raw envelopes and private report
bodies remain excluded.

The native desktop task selector keeps the execution identity as the join key for
session facts. When a session roster and task snapshot refer to the same current
execution, the roster is merged into the selector snapshot before activity-wait
presentation. A history-only task delta therefore cannot reintroduce a stale
"waiting for activity" state over a worker that the current session already
advertises; a roster from another execution is ignored.
Every history page also carries `tailCursor`, an opaque forward cursor at the
last source row the page consumed (the frozen high-water mark once `nextCursor`
is null). Sending it as `cursor` reads the rows written after that position, up
to the session's newest row at that moment, in the same bounded pages; the
reply's `nextCursor` continues within that read and its last page names the next
`tailCursor`. A forward read seeks the position through each display table's
(session, seq) index, so its cost does not depend on the history before it, and
worker rows left out of the conversation still move the position. It refuses
with `history_reset` when the session's rows at or before the position were
removed or written again, and with `invalid_cursor` for another project, task,
session or page size; the reader then reads the history from the start. This
is a response field added under the rule below (responses may add fields): the
wire version is unchanged, the native envelope stays major 2 / mapping 2, a peer
that ignores the field rereads whole histories as before, and the field's
absence tells a window that the service cannot read forward.
`history.earlier` reads the same history from its end backwards, with the same
payload, page bound and allowlisted rows. Without a cursor it returns the newest
`limit` source rows of the session in source order, with `tailCursor` at the
newest row (the cursor a complete forward read ends with). `prevCursor` names the
first row the page consumed while earlier rows remain. Sending it as `cursor`
returns the `limit` rows before that row. A historical page returns its own
`tailCursor` at the newest consumed source row. An existing `tailCursor` may
also be passed to `history.earlier` to read a bounded page ending at its
position. `nextCursor` is always null. Each display table is read through its (session, seq) index before
the position and the two are merged by position. A page's cost therefore does not
depend on the length of the history after or before it, and pages read backwards
put together hold exactly what one forward read holds. The backward cursor is
bound like a forward one. Another project, task, session or page size returns
`invalid_cursor`. A position whose row was removed or written again returns
`history_reset`. This is an added native read under major 2 / mapping 2
and an added optional response field. A service that predates it refuses the
operation as an invalid request, and a window then reads forward from the start.
`history.tail` is `history.earlier` assembled for display, so a chat opens on one request. It takes the same payload,
cursors (`prevCursor`, `tailCursor`, bound to the page size) and refusals, and returns the same rows, but `limit` counts
the rows a reader shows: display updates no reader shows are left out, and adjacent text rows of one reply (same
`replyTurn` and `questionContextSequence`, no decision card of the task positioned between them, at most 24,000 bytes
of text) are joined into one row. A joined row keeps the first fragment's `historyId`, `sequence`, `revision` and
`recordedAt`, names the last fragment's sequence in `throughSequence` (wire 1.30) and is `replyClosed` when any
fragment is. A page reads whole replies, so it stops inside one only at its 58,000-byte or 4,000-source-row bound. It
seeks each display table through the same (session, seq) index as `history.earlier`; its cost is the source rows it
scans, bounded by the scan cap. A reader that concatenates adjacent text rows shows pages read through `history.tail`
exactly as it shows the raw rows (the Workspace UI `conversation-earlier` test and the core `projections::history`
tests check this on fragmented, interleaved and card-split fixtures). A service that predates it refuses the
operation as an invalid request, and a window then reads with `history.earlier`.

`history.tailCompact` and `history.pageCompact` are `history.tail` and `history.page` with each tool row reduced to what its
collapsed row shows (native major 2 / mapping 2, an added operation; no wire minor change, because the operation and the new
text fields are discovered by the refusal an older service answers with, as for `history.tail`). The payload, cursors, refusals
and every row other than a tool row are the same. A tool step whose input, output and edit text together pass 600 bytes (or
whose command passes 400 characters) keeps its title, call id, kind, status, path, query, command (clipped), failure and
notices, and loses its `output`, `oldText` and `newText`; its `input` shrinks to a stub holding only the arguments a row reads
its target from (`file_path`, `path`, `query`, `pattern`, `report_id`, `draft_id`, `skill`, `source_ref`, `large_output_id`,
`tool_call_ref`, `node_key`, `task_id`, `url`, `kind`, `name`, `report_ref`) and the length of a `calls`/`items` list. It gains
`lazy: true`, `rowSeq` (the row's wire `sequence` as a number) and, for an edit, `editAdd` and `editDel`, the changed-line
counts its row shows. A smaller step is returned as `history.tail` returns it. The page's 58,000-byte and scan bounds are
unchanged, so a page of compact rows holds up to its 100-row limit instead of the dozen or so rows of full output.
`history.step` (`{target, sequence}`, `sequence` the wire sequence from `rowSeq`) reads one row whole, as `history.page`
reads it, in a single-row history page, and refuses `not_found` for a sequence the task's conversation does not hold. The
Workspace reads it when a `lazy` step is opened and keeps the last 64 steps read (4,000,000 characters).
A natively hosted project lists `history.page` in its `projects.status`
capabilities, and a wire-1 `history.page` query to it is answered from the same
projection, so owner messages and Request changes text read back as user turns.
A natively hosted project also lists `reports.read`. A wire-1 `reports.read` query is
answered read-only from the project store with the same bounded, digest- and
cursor-checked reader the workers use, at most 4,000 characters per page. The report
must be a published `report` of a runtime task bound to a workspace execution of that
project; any other id (another task's draft, a pipeline, an unbound task) is `not_found`.

The existing `service.subscribe` connection delivers `native_delta` batches after
an opened reader's snapshot. A same-process commit can wake that project's reader;
a separate writer process relies on periodic outbox reads unless another read
picks up its changes first. Batches identify a project stream, generation,
from/through decimal sequences and versioned task upserts/removals. An optional
`historyHeads` array carries at most 64 body-free hints for matching task
upserts. Each names the bound execution and the display source position in
that batch's snapshot. An empty-question hint confirms that the execution has
no decision cards. Missing hints use the ordinary history read.

The `nativeTaskDeltas` service capability advertises a `taskChanges` array
on task batches. If a queued batch lacks that array, the client uses the
validated task IDs in the batch to reread the affected task details. Each
entry in `taskChanges` binds to a `taskId` in the same batch and carries
the boolean fields `history`, `historyReset`, `card`, `decisions` and
`result`. An append advances the task's history cursor without rebuilding
its card. A history reset rereads that conversation from a fresh cursor.
Card, decision and result changes update the addressed task. When an affected
task is visible, `machine.call` with `op: "product.facts"` and
`params: { "scoped": true, "taskIds": [...] }` reads facts for up to 64 distinct
tasks of the active project. Its response carries those tasks' overlays,
workers, messages and comments. The client can apply adjacent batches together
after verifying their sequence ranges and entity versions. A missing interval
or new generation starts a fresh snapshot. Reconnecting does not replay
actions. See [consistency and recovery](consistency-and-recovery.md).

When advertised, `native.history.follow` opens a dedicated local desktop
connection for one project, task and execution. The socket accepts a cold
open, but Workspace first builds the visible window using bounded
`history.earlier` queries, then subscribes from their confirmed forward cursor
with the same page limit and generation. This also covers commits between the
query and subscription. Each subsequent page names its input cursor and committed
project watermark. When a complete bounded decision page fits, the service
delivers it from the same snapshot with the same revision. The normal paged
reads handle an oversized decision set or a history backlog. Closing the pane
can close its connection. A generation change, removed registration or
subscription gap ends the stream and requires resynchronization.

Coordinator fragments can carry an optional `replyTurn` identity. The
Workspace host records a closing system row with the matching identity
after it drains the prompt's display fragments. The closing row is hidden
from the transcript. A bounded historical read can report `replyClosed`
on the fragment when the closing row exists outside the returned page.
Older history without a turn identity remains visible. A closed reply
only describes display delivery and carries no result or verification status.

## Native draft writes through the existing desktop contract

The desktop sends the validated wire-1 `tasks.create` command. The native service
commits it through Rust Core. Project and actor come from the registered activation
and same-user transport. Description, saved settings and checkout choices, request
receipt and public outbox commit atomically. Repeating
the same project/actor/request identity returns its original receipt; a different
payload returns `payload_conflict`. The receipt means saved draft, never started
or accepted work. Existing title/queue watchers read committed state and
outbox updates. Task deltas use the native read stream above.

Starting with wire 1.17, `tasks.create` accepts optional `payload.draftTitle`, a
string of 1–200 characters. The writer trims surrounding whitespace and refuses
an explicit blank title. The title is saved with the draft as an owner title
(`titleState: "user"` in task projections), shares the request's replay identity,
and suppresses automatic title generation. The desktop exposes this option only
when the peer negotiates at least 1.17 and offers `tasks.create`; omission follows
the original untitled path. The field does not confer any start authority.

Attachment-bearing creates are validated (at most 8 files and 4 MiB decoded, simple names, well-formed MIME types, strict base64) and committed by Rust Core with the draft; an invalid file refuses with `invalid_attachments` before anything is stored.
Storage, authorization or owner-lease failures do not fall back after a native
attempt. No `native.command` method or native execution capability is advertised.
Starts, send/steer, stop/pause/resume, question answers and owner resolution still
use their retained handlers. The retained child is the only scheduler. Before
launching any controller the service claims a cooperative logical-project/channel
lease; a competing participating service is refused. Standalone legacy ACP
processes do not participate in that fence.

## Remote transport and version refusals (built, not qualified)

The remote endpoint (`crates/workspace-remote`) serves three ALPNs. `cortex-workspace/pair/1` carries pairing and `cortex-workspace/rpc/1` carries the workspace wire (currently 1.23, the generated `WIRE_MAJOR`.`WIRE_MINOR`; the major must match and the minor is the intersection of both sides). `cortex-workspace/version/1` is a probe that needs no authorization: the client sends one byte (`0x01`) and the host answers one length-prefixed JSON frame of constants only, `{"supported":["cortex-workspace/pair/1","cortex-workspace/rpc/1"],"wire":"1.23"}`, then closes. The reply carries no machine name, identity-derived data, device list or pairing state. After a failed pairing or rpc dial a client may probe once; a well-formed reply (at most 256 bytes) that lacks the requested ALPN is the stable refusal `remote_incompatible_version`; a failed probe, a malformed reply or a reply still listing the ALPN leaves the machine `machine_unreachable`. `service.status` reports the actual wire major and minor.

Stable refusal codes on this path: `remote_incompatible_version` (probe-confirmed mismatch), `unsupported_pairing_link_version` (pairing link in an unknown format, refused before dialing), `invalid_pairing_link`, `device_rejected` (not or no longer paired), `machine_unreachable`, `pairing_cancelled`, `remote_operation_refused` (allowlist), `remote_state_corrupt` (damaged saved state keeps remote access off) and `remote_state_unavailable` (an owner decision or revoke could not be saved). Desktop bridge refusals `version_mismatch`, `service_protocol_mismatch`, `bridge_invalid_capabilities` and `unsupported_protocol` are shown with reinstall guidance. See [security](security.md#remote-access-built-not-qualified).

## Local desktop slice (built)

The first implementation covers only the subset below. It is the contract of [CW-S02](backlog/CW-S02.md) to [CW-S12](backlog/CW-S12.md) and is described in [ADR 0014](adr/0014-local-service-transport.md). The current local wire version is 1.23. A task waiting for files may include `filesWait` with the same-project holder’s Workspace task ID and the release target text. Wire 1.20 adds an optional list of affected paths for the expandable file list. Clients use the holder’s current display title when available and otherwise show `waitReason`.

**Transport.** The desktop shell reaches the service through a native bridge. The service listens on a Unix domain socket in a private runtime directory. Frames are length-prefixed UTF-8 JSON with a 4-byte big-endian length and an 8 MiB maximum, carrying JSON-RPC 2.0 requests and bounded subscription notifications. ACP keeps its own newline-delimited framing. No TCP, loopback HTTP or WebSocket listener is used. The service serves at most 64 connections at once; a later caller waits in the listen backlog until one ends and is never accepted and dropped. The desktop bridge keeps at most 48 ordinary requests in flight, so `service.status` and the subscription's own `projects.list` resync always find a connection (see [consistency and recovery](consistency-and-recovery.md)).

For a checkout wait, the task card and subscription deltas use the existing
`warnings` array to carry `checkout_wait_work_continues` or
`checkout_wait_no_active_work`. The service reads the wait and active worker
state in one store snapshot. An owner editing lease carries this status even
when no `filesWait` holder card is available. Older services omit both codes.

An execution or review with no confirmed current executor carries
`execution_activity_unconfirmed` in the same array. The clients can show the
specific wait when one is known, or show that they are waiting for runtime
activity. Host verification has its own phase and requires no engine session.

**Operation layers.** The service handles these local operations itself: `service.status`,
`service.capabilities`, `service.subscribe`, `service.stop`, `projects.register`, `projects.rename`,
`projects.list`, `projects.status`, `projects.activate`, `projects.resynchronize`, `executions.cancel`,
`executions.prompt`, `executions.control`, `directories.search`, `directories.cancel` and `machine.call`.
The independent display-state capability is advertised by both `sidebar.read`
and `sidebar.markSeen` in `service.capabilities.methods`. A read takes
`{projectId}`; a mark takes `{projectId, marks, baseline?}`. A mark is a row
ID (prefixed with `t:` for a task, `s:` for a sprint or `m:` for a sprint
member summary) and a lowercase 16-digit hex `code`. An optional baseline
array is applied only on the first initialization; the two arrays together
are limited to 4096 marks. Both methods return `{initialized, marks}` for
the named registered project. The service commits distinct marks before
notifying existing subscribers with `{type:"sidebar_seen", projectId}`;
clients reread the project’s marks, not its board. Reconnect or subscription
resync also rereads marks. Both methods are available to the paired owner
through the remote allowlist. They do not carry any task-lifecycle authority.
`executions.cancel` resolves the public execution through the adapter and requests cancellation only of
its bound ACP session; the response says that cancellation was requested, not that the run has stopped.
`executions.prompt` durably captures an identified owner message through the existing steering path,
including during a running turn; `recorded` means capture, not execution. Continuation consumes it at the
turn boundary. `executions.control` resolves the same execution before forwarding the closed
worker-message, worker-stop and command-stop controls to `_cortex/workspace_control`. These controls
require a live owning session, not just a retained execution row. The built service advertises no
session-option or permission operation. The schema reserves `sessions.options.*` and `permissions.*` as
service operations, but they are not advertised. Adapter operations are sent to Cortex as
`_cortex/workspace`: `capabilities.get`, `project.snapshot`, `tasks.list`, `tasks.get`, `tasks.create`,
`executions.get`, `events.page`, `requests.get`, `results.get`, `decisions.list` and `decisions.get`.
`tasks.start` and `decisions.answer` are advertised only when activation has bound their handlers.
`history.page` is advertised and served from the durable display transcript/update sequence. Pages retain
source order with a project/task/session/page-size-bound cursor and a frozen high-water mark;
invalidations trigger a fresh read. User and coordinator text, plans, tool titles/status and each call's
selected target (path, command, query, skill or report reference) and non-private edit text survive
reopening; raw tool arguments, results, thoughts and private reports are excluded. An engine that sends a
call's input or result in later untitled updates (claude-agent-acp) is judged by the title and kind
retained for that call, so an untitled update of a Cortex write keeps its text and one of a report or
draft call stays private. A refused call keeps only its reason, bounded to 1,000 characters and
credential-redacted: the `message` of the runtime's `{code, message}` refusal, or a Cortex tool's own
error text; an engine tool's output is never kept. Each stored chunk of agent text keeps its message
identity, and a chunk that begins a different message than the agent chunk right before it is returned
with a leading paragraph break, so two messages never read as one. Unknown or oversized display content is
explicit, not silently clipped. The shell exposes a closed allowlist; it cannot forward arbitrary methods
or paths.

**Saved task editor and sprint archive.** These use the local `machine.call` helper; the generated public adapter wire schema is unchanged. `product.task` action `edit` delegates to the adapter's host-only, version-checked draft write. Title, description, attachment bytes and options commit in one store transaction. The helper projects the saved title over auxiliary naming. A stale version or any execution identity refuses editing.

Send `product.sprint` with `action: "close"`, `sprintId` and `confirmed: true`. Closure serializes with start admission under the existing machine lock and saves the sprint and its member archives together. A blocked reply names the members in its message (`sprint_close_blocked`, or `rework_pending` if any member has open rework). Reread the board after success: archived drafts remain drafts and carry `previousStatus: "draft"`. A repeat close does not rearchive restored tasks. See [editing and closure](local-task-execution.md#editing-saved-tasks-and-closing-sprints).

**Git text drafts.** The local machine helper accepts `product.task` actions `draft_checkout_commit {checkoutId}` and `draft_push_summary {checkoutId, remote, branch}`. Both return `{jobId}`; poll via `short_text_poll {jobId}` (no `taskId`). As with the task-bound `draft_integration_text`, the terminal reply has `source`, `reason`, `text` and `route`. Commit and squash return `message` (subject, blank line and body on model success); Push returns `body` only, and PR text has `title` and `body`. Model drafts report `source: "model"` or `source: "fallback"` with a reason. A fallback with no draft may omit all text fields. Local checkout drafts and their polls are not exposed to paired devices. A confirmed `git` action `push` accepts optional `summary` (visible text, up to 8,000 UTF-8 bytes); the summary is not part of Git's arguments or the push witness. A subsequent successful push to the same destination with no summary clears it. A task PR draft may return `source: "saved"` when its body comes from the confirmed Push summary. No generated wire schema change is required.

**Auxiliary model settings.** Machine `config.read` returns
`config.surfaces.auxiliary_models` (the saved `AuxiliaryModelOverrides`),
`config.auxiliaryModels` (observed options and the current Automatic choice),
and the surface's revision token. Machine `config.save` takes
`surface: "auxiliary_models"`, `value: AuxiliaryModelOverrides` and the
tokens from the read. A missing purpose means Automatic; the service checks a
new exact engine/model/effort and refuses stale writes. The revision and save
surface are not project-scoped. See [Auxiliary models](../configuration.md#auxiliary-models).
`AuxiliaryModelChoice.engine` also accepts `opencode` (wire 1.27).

**Model availability settings.** Machine `config.read` also returns
`config.surfaces.model_availability` (the saved `ModelAvailability`: `rules` of
`AvailabilityRule` `{scope, target, unlimited?, window?}` with an
`AvailabilityWindow` `{start, end}` of 24-hour `HH:MM` local times),
`config.modelAvailability` (`providers`: each enabled provider with its models
and whether each is open now; `pace`: each plan-limited connection's weekly
usage, reset, expected daily use and recommendation; or `problem`) and the
surface's revision token. Machine `config.save` takes
`surface: "model_availability"`, `value: ModelAvailability` and the tokens from
the read; a rule that sets nothing, an unknown target, a window whose start
equals its end or a duplicate is refused with `invalid_model_availability`, and
a stale write with `revision_conflict`. Not project-scoped. See
[Model availability](../configuration.md#model-availability).

**Action acknowledgement and refresh.** The window settles receipts before projection synchronization.
Task/sprint actions reread only their project and show Updating confirmed state separately; registry
changes still refresh capabilities and project membership. A read begun before a newer command reply
cannot overwrite that reply’s confirmed rename/queue fields. Refusals and unknown outcomes remain failures
and are never replayed. The fixed machine-helper operation `product.facts {taskIds}` returns
`{product, workers}`, composing the existing readers under one helper startup; Git inspection runs
separately and overlaps. The machine's settings reads (`overview`, `config.read`, `project.config.read`)
run in their own two-slot lane, never behind repository inspections (`repo.snapshot`), so a slow Git call
cannot delay the models a composer offers. The window's startup machine read (port query `machine.facts`)
issues only `config.read` and the activated projects' `project.config.read`; `overview` (storage
accounting, retention, worktree folder, version, GitHub CLI availability, cleanup and diagnostics) is the
separate on-demand port query `machine.overview`, sent the first time a screen that shows those fields is
on view and then repeated with each later machine refresh and machine poll. Its update carries only those
fields and leaves engine usage and the composer's options unchanged. It is not a single SQLite snapshot
across the product file and worker database, and does not change the generated wire version or mutation
checks.

**Permanent sprint deletion.** The owner command `delete_sprint {projectId, sprintId, confirmed}` maps to `machine.call` operation `product.sprint` action `delete`. The service owns preparation, task-wide cancellation and bounded completion; internal `delete_prepare`/`delete_finish` helper phases persist a start fence and retry state. The response is `{done, taskIds?, keptPaths?, reason?}`: `done: false` is explicitly incomplete, not successful deletion. Completed results replay idempotently by sprint identity. This extends the machine-helper contract, not the generated ACP adapter operation list; the wire schema is unchanged. See [deletion and file preservation](local-task-execution.md#editing-saved-tasks-and-closing-sprints).

**Creating a plan's tasks.** The owner command `materialize_plan {sprintId, version}` maps to one
`machine.call` operation `product.sprint` action `materialize {sprintId, planVersion, requestId}`; the
port sends no `tasks.create`, membership or sprint patch of its own. The service checks the sprint, plan
version and readiness under the machine lock, then creates every draft in one project-store transaction
that also replaces the saved sprint record (`planning: created`, `materializedVersion`, `taskIds`,
memberships, titles and dependencies), all or nothing. Task identities derive from the sprint, plan
version and plan key, so any repeat for a created version replays the same `{done, created: 0, taskIds}`.
The reply also lists `strayTaskIds`: tasks an interrupted earlier client-side creation left naming the
sprint without being its members; they are never adopted. Refusals: `stale_plan`, `plan_not_ready`,
`sprint_started` (another version already created), `sprint_closed`, `invalid_plan`,
`project_store_unavailable`. This extends the machine-helper contract, not the generated ACP adapter
operation list; the wire schema is unchanged. See
[creating a plan's tasks](local-task-execution.md#creating-a-plans-tasks).

**Live sprint graph.** Three further `product.sprint` actions are owner actions of the local desktop:
`live_graph {sprintId}` (a read), `set_dependency {sprintId, dependentTaskId, predecessorTaskId, present,
expectedGraphRevision}` and `move_priority {sprintId, taskId, direction, expectedGraphRevision}` with
`direction` exactly `up` or `down`. The read replies `{contractVersion: 1, sprintId, graphRevision, complete,
members, priority, order}`; an edit replies `{changed}`; a refusal is `{ok:false, code, message}`. A client that
does not recognize `contractVersion` 1, or an older service that refuses the action, is read-only. The graph
revision is an opaque 64-hex snapshot token: an edit names the revision it was made from, a stale one is refused
with `stale_graph_revision`, and after any change, stale refusal, lost reply or `graph_save_unconfirmed` the client
reads again before another edit. The actions never write the approved plan, history or `materializedVersion`. The
live read is routed on the read lane; the edits take the writer lane. Paired remote devices are refused all three,
the generic sprint `patch` accepts no dependency, revision or priority field, and the ACP wire schema is unchanged.
Two more owner actions decide a sprint revision a sprint task proposed after an owner change:
`apply_revision {sprintId, revisionId, expectedGraphRevision}` and `reject_revision {sprintId, revisionId}`, both
replying `{changed}` and refused to paired devices; the read carries the newest revisions as `revisions`. The
model side has the coordinator-only `sprint_revision_submit` tool and `sprint_graph` `include: "pending_descriptions"`,
whose contracts are their advertised schemas. See
[re-checking the sprint after an owner change](local-task-execution.md#re-checking-the-sprint-after-an-owner-change). Fields, rules and refusal codes:
[live sprint graph](local-task-execution.md#live-sprint-graph-and-execution-order); rationale:
[live sprint graph ownership](adr-live-sprint-graph.md).

**Coordinator activity and observed routes.** `history.page` rows optionally include
typed worker-shaped `activity`; bookkeeping is hidden while continuation still
consumes its sequence. The machine `workers` helper exposes that same retained
feed through `workerId: "coordinator:<taskId>"`, with the task in `taskIds`, without
adding a coordinator to ordinary worker lists. Task list/detail adds nullable
`coordinatorRoute`. Worker list/detail uses each provisioned engine attempt's native
configuration confirmation for `route`, not dispatch intent or machine defaults;
`routeAttempts` retains the audited fallback chain. Both route objects contain
readable `model` and `effort` strings only. An unconfirmed route is null; an
unreported effort is empty. See [recorded data](local-task-execution.md#recorded-data-and-pending-questions).

**Machine versus project state.** `service.status` alone decides whether the machine is connected: while
connected, two failed checks in a row take it offline, and one is followed by the next poll. A refused,
slow or failed request is that action's answer and never changes the connection. `projects.register` takes
`{root, displayName, create?, newFolder?}`: `root` is any folder the owner can write to, `~/` is the
owner's home, links are resolved once, and `project_folder_missing` is returned until the caller sends
`create: true`. `newFolder: true` creates exactly that one folder inside an existing parent, returns
`project_folder_exists` when the name is taken, and removes the folder again if registration is refused.
`projects.rename {projectId, displayName}` changes only the name shown. `projects.status` reports `state`
(`ready`, `starting`, `recovering`, `failed` or `inactive`) with a stable `reason` code. An activated
project with no working child stays registered and the service restarts its controller with backoff (never
a task); `service.subscribe` announces `project_state` when a child starts or stops (or a merge settles), and
the desktop rereads that project and its `projects.status`, and everything, capabilities included, only
when the project's activation changed or its runtime is now ready while the last capability read found no
ready runtime (no `tasks.create`): a runtime that comes up after that read, such as a retried activation or a
recovery after a restart, otherwise left New task's Save draft, Start and attachments off. `remote_state` (remote access changed) rereads only an open
remote access page. `owner_state` (a sudo prompt opened or closed, or a recheck settled an owner action) rereads `askpass.list` and `owner_actions.list`; each is also read on connect and every 30 s as a safety net, only while the window is shown. A change the service makes to a project's owner state in the background, such as a
sprint planner question or plan, a planning failure or a sprint queue change, is announced as
`invalidation` for that project when it is saved (the hourly storage-retention pass announces the same `invalidation` frame when it changed a project), and the desktop rereads that project; the desktop has no
facts poll to wait for. `native.pick_folder` is the desktop's own folder chooser. It is answered by the
shell, not the service. The bridge marks a refusal `refused:<text>` so a client can tell it from a reply
that never came, which stays an unknown outcome.

**Sudo prompts.** `askpass.list {}` returns open prompt metadata and the phone-answer setting, never an answer. Prompt metadata may include the challenge text, `savedAvailable` and `savedExpiresAt` (Unix milliseconds); availability can change before delivery. The client derives whether to show the duration selector from the advertised remember method and the prompt's task identity. The advertised `askpass.answer` takes `promptId` and either a password or `cancel: true`. `askpass.remember` takes `promptId`, `password` and numeric `hours` (1, 3, 8 or 24). `askpass.useSaved` takes only `promptId`. Both timed actions answer one exact prompt; `outcome: "answered"` records delivery, not authentication. `askpass.forget {}` clears saved entries and returns `forgotten`, not secret data. Timed actions require the advertised capability; older services retain one-time answers. Paired phones need the owner's credential setting for password-bearing actions and saved use, not for cancel or forget. See the [security boundary](../../SECURITY.md#owner-password-for-sudo-askpass-and-host-rerouting).

**Folder search.** `directories.search {session, query, limit?}` finds folders on the machine for the Add project flow, and `directories.cancel {session}` stops one. Shared closed Rust types live in `crates/workspace-protocol/src/directories.rs`: a client sends only the text the owner typed, and `limit` is 1 to 100, 30 by default. The reply is `{query, home, entries:[{path, git}], complete, stopped?, scanned?, cancelled?}`. `query` echoes the request, `home` is that machine's home, `git` says a `.git` exists there, and `complete` is false when a limit ended the walk. A blank query answers at once with the home and starts nothing. A newer search in the same `session` replaces the one before it, which answers `cancelled: true`.

The service runs the native directory search (`crates/workspace-service/src/directory_search.rs`), one
worker thread per search and at most two at a time, and chooses every root and limit itself. A typed path
anchors the walk under its parent; a fragment walks the home, `/mnt`, `/media`, `/srv` and the parents of
registered projects, all inside the allowed root. The walk is breadth first, reaches 12 levels, 20,000
folders, 200,000 directory entries and 50,000 entries per folder, and stops after two seconds. After 5,000
folders it stops as soon as it holds a confident match. A search stuck in a read answers with what it has
shortly after the deadline, and the service answers `directory_search_timeout` when no slot frees in time.
It skips unreadable folders without an error, hidden folders unless the typed name starts with a dot,
build output such as `node_modules` and `target`, every `.cortex`, and the service's private state and
runtime directories. Links are offered, walked only while they stay in the tree, and each real folder is
walked once, so a link loop ends. It reads directory entries and asks whether `.git` exists; it never
opens a file. Like every other request it never changes the machine's connection.

**Owner terminal.** The local service separately advertises `terminal.open/read/write/resize/close`; these
are not Python adapter or model MCP operations and do not use the durable mutation ledger. Shared closed
Rust DTOs live in `crates/workspace-protocol/src/terminal.rs`. Open carries `{projectId,cols,rows}`, read
carries `{projectId,sessionId,after}`, write carries `{projectId,sessionId,data}`, resize carries
`{projectId,sessionId,cols,rows}`, and close carries `{projectId,sessionId}`. Open/read return
`{sessionId,data,next,truncated,exited}`, with byte-array output and a safe-integer byte cursor; a gap is
explicit. Write returns the accepted UTF-8 byte count, including a possible short write, never a
command-completion receipt. Resize/close acknowledge `resized/closed`. Open reattaches the project's
existing session and returns its retained tail. A lost response never replays input; explicit reconnect
reattaches output only. The service, not the client, resolves the initial project cwd and user's shell.
See [authority, bounds and cleanup](security.md#owner-terminal-built-local-linux).

**Machine helper.** `machine.call {op, projectId?, params?}` is answered by the native machine host
(`crates/workspace-service/src/machine`; the former Python helper `machine_tools` was removed), one
bounded call at a time, for what is not a runtime fact: Git status, history and actions; file reads and
owner saves; worker activity read-only from the project store; Cortex settings through the configuration
management API with its revision checks; machine settings, storage, diagnostics and cleanup; and the
owner's own records. `op` is a closed set checked by both the bridge and the service. `repo.file` returns
a file's text with its `revision` (the SHA-256 of its bytes), `readOnly` and `writer`.
`repo.file.save {checkoutId, file, text, revision}` answers `saved` with the new revision, `conflict` with
the current one (null when the file is gone) or `writer_active` with the task holding the checkout;
`revision: null` means the file must not exist. `repo.list {checkoutId, dirs, overview}` reads one level
of each named checkout folder (at most 32, `""` for the checkout itself) by descriptor without following
links: each entry's `name`, `dir`, `link` and Git's `ignored` verdict (null when Git cannot judge it), at
most 500 per folder with `more` (a lower bound when `exact` is false), or a per-folder `code` and
`message`; `overview: true` adds what the repository snapshot's tree leaves out, collapsed (`path`, `dir`,
`ignored`; at most 5,000, `truncated`). It never lists `.git` or Cortex's private names and refuses a path
outside the checkout. `repo.locate` is the service's alone: the bridge asks it where to open a file, and a
page cannot call it. The service supplies the project root and state directory itself, so a client names
only a registered project and a path inside its checkout. These facts move without the runtime's project
version moving, so they are not projections: each read replaces the last one for that project, and the app
rereads them on a short poll. Owner records (titles, acceptance, Ready to merge, closing, archive,
sprints, unsent queue and review comments) live in the service's private state as
`product/<project>.json`, never in a project's `.cortex`. Archive purge now removes the bound runtime and
adapter rows through journaled cleanup and reclaims space through the store's
retention path. Active or unknown executions
are protected; unmerged work requires the owner decision. See [task execution](local-task-execution.md).

#### Read-only Settings comparison

On the authenticated local Settings transport, call `machine.call` with the following arguments. This example uses a
fixture catalogue and treats the inactive saved profile `balance` as the intended target without requesting replacement;
use the exact enabled model IDs from the local catalogue in a real request.

```json
{
  "op": "settings.assistant",
  "params": {
    "action": "compare",
    "goal": "balanced",
    "models": [
      {"engine": "claude-agent-acp", "id": "opus"},
      {"engine": "claude-agent-acp", "id": "sonnet"},
      {"engine": "claude-agent-acp", "id": "haiku"},
      {"engine": "codex-acp", "id": "gpt-6.2-sol"},
      {"engine": "codex-acp", "id": "gpt-6.2-astra"},
      {"engine": "codex-acp", "id": "gpt-6-luna"},
      {"engine": "codex-acp", "id": "gpt-6.1-terra"},
      {"engine": "opencode", "id": "openkodo/demo"}
    ],
    "target": {"kind": "saved_profile", "name": "balance", "replace": false}
  }
}
```

No `projectId` is needed. The supported goals are `saving`, `balanced` and `quality`. Supply a nonempty `models`
array of exact `{engine, id}` pairs for enabled catalogue models. An optional `automationModels` array uses the same
shape and may contain only selected OpenCode models; without it OpenCode remains manual-only. `target` also accepts
`{"kind":"active"}` or `{"kind":"new_profile","name":"<name>"}`. Omitting the target means active settings. Defaults
do not come from chat. The request names a preset, not a free-text message or an assistant model.

A success returns the normal `ok: true` envelope with `result.comparison`. It contains `goal`, `models`,
`automationModels` (opt-ins actually automated), `manualOnlyAutomationModels`, `target`, `activeProfile`,
`reference`, `sections`, `work`, `coordinator` and `reasons`. The six sections are `routing`,
`model_availability`, `auxiliary_models`, `user_defaults`, `mcp_policy` and `connection_limits`. Each has an
`active` comparison against current settings and an `infinity` comparison against that saved reference. If that
profile is absent, `reference` is `absent` and each `infinity.status` is `reference_absent`. If it is present,
the machine-wide model availability and auxiliary models have `infinity.status: "global_only"`; those two sections
also have `disposition: "global_only_not_saved"` for named targets.

The action uses the same compiler, validation and redacted display projection as the staged preview. It returns MCP
counts and anonymized connection slots, not raw settings, credentials, connection IDs or launch configuration. Neither
a success nor a refusal dispatches a model, starts a refresh, changes chat history or a pending preview, or saves or
activates a profile. A refusal uses the normal machine error envelope (for example `invalid_goal` or `invalid_models`).
Apply-only target checks do not run for comparison, so a displayed target is not evidence that an apply would succeed.
There is no preview `id`, private binding or revision token in the response. `Confirm` requires a separately staged
preview and retains the usual freshness and replacement checks. See
[Preview, comparison and confirmation](../features/settings-assistant/index.md#preview-comparison-and-confirmation).

`task.diff` is an owner read for one retained task path. It accepts a registered
`taskId` and checkout-relative `path`, validates the path, and reuses the task's
recorded base and worktree identity. It returns one bounded file diff or an
explicit reason when Git, the task checkout, or the recorded revision cannot be
confirmed, or when that file still exceeds the display limit. It never
materializes the complete task diff or changes the checkout. The Changes view
can therefore show names and counts first and read one file only when the owner
opens it.

**Local Git and review facts.** `repo.snapshot` and `product.read` expose `hasGit`. A non-Git snapshot still contains the project file tree and its main-folder checkout; Git-only controls must not be inferred from a non-null snapshot. Initialize explicitly through `machine.call {op:"git", projectId, params:{action:"git_init"}}`; the service also accepts the project-scoped `op:"git_init"` alias. This only runs `git init`, refuses an existing repository and returns `{done:true, hasGit:true}`. A native bridge with a closed operation list must allow the alias before using it; the existing `git` route avoids needing that extra bridge operation. No commit, remote, account configuration or task start is implied. `product.read.tasks[taskId].reviewActions` exposes the owner review gate; see [review behavior](local-task-execution.md#integration-and-conflicts). These helper facts are reread independently of runtime projection versions.

**Mutation envelope.** `{protocol:{major,minor}, requestId, projectId, actorId, operation, target, expectedVersion, ownerEpoch, payload}`. `expectedVersion` is 0 for creation and a positive per-entity version afterwards. `ownerEpoch` is required for execution and decision authority and is null before ownership exists. The service derives the actor from the authenticated local peer, so client JSON cannot choose another actor. Public sequence numbers, versions and epochs are decimal strings. Result Accept sends `results.get.version` (the UI's `sourceVersion`) with the reviewed digest to `product.task`; the displayed result sequence is not that source version. The persisted acceptance retains the source version. Board and detail reads keep the saved `acceptance.version` and `acceptance.digest` unchanged and can add `acceptance.displayVersion`, the task-local result ordinal used by labels only. Consent to Automatic finish after manual acceptance still binds the exact result version and digest. A rerun that records a technical blocker still changes evidence: refresh the source version before accepting. Control replies with a refusal outcome and message are not successful no-ops.

**Receipt.** `{requestId, outcome, target, entityVersion, executionId?, ownerEpoch?, reason?, recordedAt}`. Outcomes are `recorded`, `already_resolved`, `stale_version`, `stale_epoch`, `superseded`, `expired`, `unauthorized`, `unsupported`, `busy`, `invalid_request`, `payload_conflict` and `unknown_outcome`. A recorded request is not displayed as completed work.

**Idempotency.** A key binds actor, project, request identity, operation and a canonical payload digest computed by the server. The original receipt is stored in project storage. The same key with the same input returns that receipt; a changed input conflicts. An ambiguous command is looked up by request identity before any retry. Prompt text is never used as a deduplication key.

**Identity.** Public task identity, public execution identity, runtime task identity and ACP session identity are distinct. A runtime plan revision is not the public entity version. A generic ACP session identifier is never returned as a task identifier.

**Mapping version 1.** Runtime lifecycle maps to public phases as follows: draft without execution is `not_started`; CREATED, PLANNING and PLAN_READY are `planning`; EXECUTING is `execution`; REVIEWING is `review`; VERIFYING is `verification`; RECONCILING and ANSWER_READY are `finalizing`; WAITING_USER is `waiting`, with the wait reason shown separately (the reason `answer_delivered` marks an answered task: its answer was delivered, it stays open and waits for the owner's next message); RECOVERING is `recovery`; PAUSED is `paused`; BLOCKED is `blocked`; FAILED is `failed`; CANCELLED is `stopped`; COMPLETED is `result`, which is not human acceptance. A missing, unrecognized or contradictory value is `unknown` with a warning. Percentages and time estimates are never produced.

**Close with conflicting records.** The confirmed `product.task` action
`close_unconfirmed` binds the current Workspace task ID, execution pointer and
displayed task version. Core checks the project's owner and an explicit
contradiction, then commits a close receipt, a new task version and a task
outbox entry in one transaction. The projection keeps the execution state
unknown with `contradictory_evidence` and adds `owner_closed_unconfirmed`.
The latter describes an owner disposition, not runtime completion or permission
to act on a disputed binding. The task action boundary refuses ordinary mutations
while records disagree. The Workspace Board and List show the disposition as
**Closed, not verified**, separate from Done.

**Return for rework.** Use `product.task` with `action: "rework"`, `taskId`, a
`requestId`, nonblank `text`, and optional uploaded attachment references in
`attachments`. Read eligibility and identity from the task in `product.board`,
`product.read` or `product.facts`: use `reworkVersion`, `reworkExecutionId` and
`reworkOwnerEpoch` as `expectedVersion`, `executionId` and `ownerEpoch`.
The last two are null for a closed task that never ran. Check `reworkAvailable`
and warn before sending if `reworkWarnings` contains `dependents_started`.
On a recorded reply (`done: true`, `state: "PLANNING"`, `reworkEvent`), reread
authoritative task facts; the reply is not a new result. Do not send a follow-up
ordinary prompt or a private `reopen` overlay action. See
[rework eligibility and behavior](local-task-execution.md#return-for-rework).

**Local dictation.** The owner-only native/socket surface offers closed voice
controls, separate from the ACP/project wire schema. `voice.settings` reads the
machine's language, lease status and both pinned models' integrity status.
`voice.setLanguage` accepts only `ru` or `en` and persists the selection for the
current channel; an active lease refuses changes. `voice.start` and
`voice.download` take a request identity and bind the current machine language
to a recording or model-only download, respectively. `voice.read`, `voice.stop`
and `voice.cancel` take that session's random identity. Session replies carry
the bound language, phase, percentage, seconds, bounded transcript and fixed
error code, never audio. One read-refreshed lease is allowed; ten seconds without
reads or service stop cancels it. Stop finalizes a preview, never a prompt.
No path, URL, executable, environment or send parameter is accepted.
See [voice input](local-task-execution.md#local-voice-input).

For native-owned executions, worker guidance/stops, host-verifier stops/reruns and next-use task settings use the same `executions.control` actions without Python mutation fallback. Guarded-only settings and exact stored check identities are described in [native task controls](local-task-execution.md#native-desktop-task-controls); these controls do not certify work or grant broader permissions.

**Task options.** `tasks.create` may carry saved per-task settings and main/worktree checkout kind. Settings apply only to that task; the owning session accepts idle composer changes through `executions.control` with action `task_settings`. `service.capabilities` must explicitly advertise `taskWorktrees: true` for the desktop to offer the choice. `tasks.start` creates the worktree under the configured machine root and records the binding in the shared logical project store. Task views use `checkout.id`; `checkout.unavailable` marks history and recovery, not main. Confirmed `product.task` action `close_remove_worktree` is separate from ordinary close. The optional boolean `checkout.cleanupRetryReady` describes a recorded cleanup attempt: it is true only for an owned checkout whose earlier cleanup was retained as `worktree_dirty` or `worktree_occupied` and whose current removal preflight passes. True enables a fresh confirmed request, including on a closed task, without making its unavailable checkout usable for other actions. False blocks retry even if the checkout is otherwise usable; omission is not evidence of retry eligibility. The service revalidates the original checkout and its eligibility; it does not requeue uncertain or completed removal. Finish previews `integrationFacts.deleteWorktree`; `product.integrate` supports `deleteWorktree: false` to opt out of default cleanup after an owned-worktree squash. Where cleanup runs, `worktreeCleanup` reports its separate outcome. Automatic queues advance in the activated service child, never from a screen read. `projects.remove` removes the locator and stops its child without deleting the repository/store; native `native.open_editor` resolves a registered project before invoking the installed editor. See [task execution](local-task-execution.md) for unavailable features and safety limits.

**Local file manager.** The native desktop bridge adds `native.reveal_file` to `service.capabilities.methods` when the session bus has an active or activatable `org.freedesktop.FileManager1` provider reachable via `gdbus`, or a system folder opener is installed. The closed request is `{projectId, checkoutId, file}`; the bridge resolves the checkout-relative file via `repo.locate`. It calls `ShowItems` with one encoded local file URI and an empty startup ID, or falls back to opening the containing directory. `{"outcome":"opened"}` acknowledges handoff, not a confirmed selection. Resolution or launch can be refused. Neither the phone nor the remote service tunnel accepts this method.

**Start.** Saving a draft never starts an execution. An explicit start is idempotent by request identity. `busy` means the target task already has an execution, not that another project task is active. Other Workspace executions, unbound/unknown starts and ordinary ACP tasks never refuse a different task's start. Conversely, pending, unknown or running Workspace starts do not block a new ordinary ACP first prompt; source-event replay still returns its original task. Version, owner-epoch and host readiness checks still apply. A start is recorded and claimed before it is dispatched into a fresh ACP session; a crash leaves that task's execution unknown, and the operation is never replayed automatically. Sprint queue dependency selection and pausing belong to the service scheduler; manual `tasks.start` has no sprint-order check. An `end_turn` stop is not completion.

**Questions and answers.** Durable pending questions are read by question identity, option identity, batch
membership, execution and session binding, owner epoch and per-decision version. An identified single or
batch answer is all-or-nothing. A winning answer triggers the existing continuation. When the activated
adapter advertises `attachments: true`, each answer may carry
`attachments: [{name,mimeType,size,sha256}]`, references to files uploaded once with `product.attachment`
(inline bytes refuse with `inline_attachment_refused`); the service reads their bodies when it records the
answer. Multiline text is delivered unchanged. The whole submission is bounded to eight files and 4 MiB
decoded bytes. Answer resources and runtime source references commit with the winning answer; stale input
captures nothing. `executions.prompt` accepts the same optional attachment references and snapshots their
bodies through the ordinary prompt-resource path. Queue records retain the references privately; Edit
restores them. See [attachment behavior and limits](local-task-execution.md#attachments).

**Results.** A result has a result identity and version, an execution binding, text, evidence references and digests, checks with explicit outcomes, and an optional observed workspace digest. A missing check is `not_run` or unknown, never a pass. `sequenceNumber` is the plain result ordinal displayed to the owner (first result is v1); the entity `version` remains separate for reconciliation and digest binding. Acceptance and merge are not part of the result contract.

**Worker display metadata.** In native machine facts, General and Explorer workers may carry optional
`roleLabel` and `competencies` alongside the unchanged `role`. The scoped product facts can also carry
a task's current accepted `workerPlan`, including node labels before dispatch. These fields describe
presentation, not identity or authority. Clients can read older replies without them. The same
label is used as the display author when the runtime publishes an inline worker result; published
reports and caller-supplied author metadata are not rewritten.

**Worker activity and delivery.** The machine helper projects real assignment, prose, tool and
command-control rows. One attempt-bound continuation pages both task events and command-control/guidance,
carrying both namespace positions. A worker DTO is bounded to 64 KiB and 200 combined events; snapshots
share a 512-KiB history budget with a 768-KiB envelope ceiling. Deferred rows retain their continuation.
Oversized metadata refuses explicitly; text clipping names the retained/original byte counts and leaves
stored content unchanged. Older guidance includes delivery status and attachment names. Task-only legacy
cursors require reopening history. Direct owner text and optional attachments are recorded for one live
worker channel, then resource references are delivered at its next successful Cortex call. Delivery
records response construction, not model acknowledgement/action. No immediate-interrupt, withdrawal or
fallback-to-next-prompt claim is made. Native engine actions have no Cortex command-stop receipt.

**Task pause.** Owner controls distinguish durable task pause/resume, confirmed terminal close, and engine-turn cancellation. Pause records the previous state and task-level question identities and commits public versions/invalidation in the same transaction. It does not reject merely because background progress advanced the display version; Resume does check that version and owner epoch. A paused task rejects model mutation and cannot answer a question. Explicit Resume after restart restores only the exact recorded session metadata and re-enters the runtime continuation path. Pending worker question/access waits retain their identities too. The runtime fences old worker channels and records a new-attempt continuation with the saved decision, revalidating access rather than transferring the old grant. Unknown outcomes still block replacement. Resume is not a user message or answer. Individual worker cancellation still ends its waits. These controls are not model MCP tools.

**Worker reports.** `reports.read` returns only published reports referenced by retained worker results in the selected project. The shared ReportQuery/ReportPage schemas define its bounds. The reader checks the immutable digest and report-bound cursor and returns at most 4,000 characters, with total character count, partial flag and next cursor. Private runtime state and arbitrary paths are not report targets.

**Review requests.** Review comments are stored as drafts and marked sent only after durable prompt capture. A check rerun is a retained-result-bound runtime control, not a prose request to a model or a client-supplied command launcher. The server resolves the exact retained command and checkout, records the request before execution and uses its verification runner. A recorded request alone is not a pass. Only fresh complete matching evidence closes the check; technical launch/policy blockers remain visible as check metadata. Open worker-check acceptance requires both that recorded technical reason and explicit owner acknowledgement. Steering clears stale acceptance/Ready-to-merge overlays; live runtime work wins over a stale overlay.

**Events and snapshots.** The public project outbox sequence is separate from runtime, task-event and transcript sequences. A snapshot and its high-water mark come from one read transaction. Clients reconnect with a snapshot followed by events after the cursor, ignore duplicate events, reject backwards entity versions and resynchronize on a gap or an expired floor. Each in-scope writer appends its event in the same transaction as its state change.

Capability replies to a version-1 client at minor 6 or earlier retain its original 1-MiB advertised frame bound; new peers advertise 8 MiB. Limit negotiation intersects only fields both peers supplied. Existing small requests without attachment fields remain valid. Large screenshots require updated transport components; an older peer is never promised the larger budget.

**Sprint checkout.** The owner-only `product.sprint` create command also accepts optional `checkout: {kind: "main" | "worktree"}` and retains it with the sprint. Only those two kinds are accepted; paths and branch overrides are refused there. The service copies that kind into each materialized task’s saved `tasks.create` options, so `tasks.start` prepares a separate checkout for each worktree task in Manual and Hybrid. The Automatic queue refuses worktrees. Planning itself creates no checkout. This is an optional owner-product field, not a change to the generated runtime wire schema; older sprints without it keep their per-item/default behavior.

**Sprint and review resources.** The owner-only `product.sprint` create/note commands accept optional
`attachments` with the same validation as task creation. Saved sprint and conversation projections retain
references to their files (`product.attachment` uploads each file once and reads one back by digest); old
records without the field remain valid. The sprint's planning task receives them as its own draft
attachments (ordinary ACP image/embedded-resource blocks), not serialized base64 prose. Its cumulative
input shares the eight-file/4-MiB bound, checked before saving a note. Review add/edit comments retain
optional attachments; sending comments forwards their combined resources through `executions.prompt`
before marking comments sent. Queue edits preserve attachments when omitted and replace them when
supplied. Conflict-resolution guidance carries attachments through the same prompt route.
`product.read {taskId, attachments:true}` returns only the selected task's saved creation bytes for
on-demand read-back, without enlarging board DTOs. Product-state saves refuse explicitly before exceeding
the frame budget.

**Limits, version 1.** 50 task summaries per page; 100 events or history rows per page; 64 KiB of content per response page; 8 MiB per local JSON frame; 500,000 characters per description, message or answer (wire 1.19; 32,000 before, and a peer that still reports 32,000 is negotiated down to it); request identities of at most 128 characters. Oversized content is marked unavailable or delivered through bounded text pages; it is never silently truncated.

**Version.** The public wire version is 1.23 (prior fingerprints remain in the lock), independent of the product version and of ACP protocol version 1. The schema is canonical JSON Schema 2020-12 with a committed fingerprint. Commands are strict; responses may add fields. Since 1.21, `tasks.create` accepts `checkout.existingBranch`, an exact local branch name for a standalone task. With checkout kind `main`, Start requires the project folder's symbolic HEAD to name that branch. A change returns `project_branch_changed`. Drafts without a saved branch follow the project folder. With kind `worktree`, Start resolves the corresponding `refs/heads/` ref and requires that branch to be free for a new linked checkout.


### Local project release policy controls

The desktop advertises the `projectRelease.propose`, `projectRelease.show`,
`projectRelease.approve`, `projectRelease.run`, and `projectRelease.status`
service methods. The proposal and show methods take `projectId`. Approval
also takes the reviewed `expectedRevision` and an optional
`acknowledgeUnmappedRules` decision. Run and status take `projectId` and
`taskId`. A designated `tasks.create` carries
`projectReleaseQualification` with one approved `policyId` and
`policyVersion`. The paired phone cannot approve, inspect or opt into the
local policy controls. See [verification](../project/verification.md#discovering-project-release-checks)
for the owner flow and CLI.

Wire 1.31 adds the optional `profile` (`ProfileRef`: `id`, optional `digest`) to the task `settings` of `tasks.create` and of the sprint and `task_settings` controls: the saved settings profile a task or sprint runs under. An `id` without a `digest` is pinned by the service when the settings are saved (the profile's routing, defaults and session-limit sections are copied into a content-addressed snapshot and the digest is filled in); a `digest` keeps the pinned content. A project's own default profile is not on the wire: it is the owner-product action `product.sprint` `project_profile {profile: id | null}` and the `profile` field of `product.read`. See [settings profiles](../features/routing-and-fallback/index.md#settings-profiles-per-project-sprint-and-task).

Wire 1.30 adds the optional `throughSequence` to a history row: a `history.tail` row that joins adjacent text fragments names the last fragment's sequence.

Wire 1.29 adds the optional `maxSlots` (concurrent model sessions) and `rpm` (requests per minute) integers to a model-availability rule; absent means unlimited. A rule that sets only one of them is valid.

The task `spend` read carries an additive `timeBreakdown` object (wall time and category durations and counts from the runtime's events, the category the task is in now, `observedAt`, `truncated`). It rides in the task facts product, which the wire schema does not enumerate, so the wire version is unchanged; an older service omits it and the Work details fold stays hidden.

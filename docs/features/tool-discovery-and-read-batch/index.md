# Tool discovery and read batches

Source: the advertised tool schemas in `crates/cortex-engine/src/schema.rs`, the brokered gateway in `crates/cortex-engine/src/gateway.rs`, and the native handlers in `crates/workspace-service/src/native_documents.rs` (discovery) and `native_batch.rs` with `CorePolicy::batch` in `native_sessions.rs` (batches).
Focused coverage includes the `cortex-engine` gateway tests, the
`workspace-service` `native_batch` unit test and the `native_sessions` gateway
scenarios `recovery_project_operations_and_structured_tool_errors` and
`read_batch_original_size_and_image_delivery`.

The broker's tool-list receipt compares observed names with the authenticated
channel's current role, profile, stage, and host-supported tools. A missing
expected name, malformed list, or unavailable channel expectation makes the
receipt incomplete; a correctly restricted list is complete.

## Additive, not an evaluator

Discovery lists the batch members available on the current channel. For
outstanding required reports and sections, use direct `read_report` calls
through every continuation page. Only optional reports can be batched.
For peer coordination, discovery
lists other tasks in the project. A context request needs one exact peer ID.
Command status and wait resolve one exact receipt on the issuing channel,
including an older wrapped reply. A historical reference in a handoff
identifies evidence. A new channel can use only its authorized report and
output reads. An unconfirmed monitor leaves the outcome unknown.

Code index preparation records a bounded cause for a failed attempt.
A startup timeout or unavailable connection can trigger one background
attempt after initialization. A recognized abort ends that attempt sequence.
The service authenticates the original channel again before publishing the
background result to its context.

`tools_discover` returns a bounded names-first catalogue or one exact effective
Cortex `tools/list` record, including current role/stage narrowing and engine
metadata. Unknown and unoffered names have the same value-free error. Discovery
never inspects external MCP servers or grants permission to call a tool.
The Codex code-mode cheat sheet lists every tool served on the channel within
its byte budget. Use `tools_discover` for the live schema of an entry without a
signature.
The advertised `result_submit` guidance follows the current assignment stage.
Execution workers report objective status and cite current-attempt evidence.
Reviewers submit a verdict with the applicable coverage, findings or blockers.
When the same channel offers `write_report`, its guidance explains how to pass
the returned report ID to `result_submit`.
Write authored prose for `result_submit` in English regardless of chat language;
preserve quotations, paths, commands and identifiers exactly. The live schema
also carries the current role and stage requirements, so inspect it before
submitting rather than relying on a remembered shape.
For external tools, consult the engine's session tool list or search if offered.
Use the name, description and schema advertised there, not the Cortex namespace
or a tool's display title. An absent code-index tool calls for the applicable
project-read fallback, not a guessed alias.
The runtime itself applies the bundled code-memory graph, so nothing depends on a model remembering to ask:

- At session start the runtime indexes the session's checkout (a linked worktree is its own project) and records a `NATIVE_CODE_INDEX` event. The channel's capsule carries `code_index`: the project name to query and `state` `fresh`, `stale` (files changed after the index was taken) or `unavailable` with a reason. An index that cannot be built never stops the session. A recognized abort reports `before_publication`. The explicit tool reply also reports whether the catalogue confirms a previous index. The runtime adds `semantic_manifest_failed` only when bounded journal evidence supports that cause; it never includes raw journal text or input paths. Once the worker's writes have been quiet for the early-check debounce, the runtime re-indexes the checkout itself through that session's own code-memory connection, serialized with the worker's calls (never overlapping a mutating one), and `state` returns to `fresh`; a later write makes it `stale` again. A refresh that cannot run (no live connection, a failed or aborted index) leaves it `stale` and records `NATIVE_CODE_INTEL_SKIPPED` with section `code_index_refresh`.
- A review packet carries `affected_symbols` with at most 60 lines from the
  graph's `detect_changes`. A task-file review uses changed symbols in required
  files from the current slice, then ranks them by their direct callers.
  Callers can come from elsewhere in the checkout. Whole-checkout bindings
  retain the wider graph.
- A worker's capsule carries `test_impact_hint` once its writes have been quiet for the early-check debounce, when the graph selected a subset of tests with at least one test lane. The hint is advisory and marks omitted lanes with `truncated`. Confirm affected behavior and dependencies against project sources and test configuration before selecting final checks.
- When the graph is missing, not built or times out, the section is omitted and a `NATIVE_CODE_INTEL_SKIPPED` event records the section and the reason.
- Optional affected symbols and test hints share one graph session slot. They wait up to one second for it. A longer wait records `code_index_queue_timeout` and skips the requested sections. Time spent waiting counts toward the 60-second session budget. Review and final verification still run.

Existing individual tools and ordinary engine loading remain available to the authenticated role.
This is not a Cortex-owned Code Mode sandbox or a two-tool replacement for MCP.

Bursts of direct reads wait for capacity in the bounded MCP ingress queue.
If the queue fills, outstanding uncommitted command launches are fenced with
`command_ingress_overloaded_before_start`. The stream remains usable.

A direct gateway call with an unexpected property in a closed argument object
returns `-32602` (`invalid_arguments`), with reason `unexpected_property`
and the offending path in `error.data.field`, for example `arguments.artifacts`
or `arguments.checks[0].closed_by`. The unknown key segment is bounded and
quoted when needed. The gateway omits the argument value and includes the field,
reason and correction hint in the message as well as structured error data.
Authority refusals also carry their stable code and correction hint in the
message, so clients that display only the message can relay both.
For Codex, an exact paired `read_batch` or `result_submit` gateway refusal with
transport code `-32001` preserves the recognized refusal code and matching
gateway hint in the message; tool validation guidance still comes from the
current advertised schema.

`read_batch` is offered to every role whose catalogue lists it (every
coordinator, worker and consultant catalogue), and discovery entries mark the
batchable reads with `read_batch_supported: true`.

`read_batch` groups explicitly selected independent read-only reads:
`project_read` (files and directory listings), `project_git` (status, diff and read-only history),
`read_skill`, `list_reports`, `read_report`, `read_draft`, `list_sources`,
`read_source`, `read_large_output`, `read_capsule`, `tools_discover`,
`command_status` (workers) and `task_get_context` and `list_route_options`
(coordinator), and only those the calling channel is itself offered. Each
catalogue advertises its own item enum (the consultant's lists no project, Git or
command tool). The same schema includes each member's exact argument contract,
derived from the effective direct tool after role and stage narrowing. For
example, discover `read_batch` by name and look under
`inputSchema.properties.calls.items.allOf`: the `if` selects the tool and
`then.properties.arguments` supplies its exact schema. In Codex code mode the
generated cheat sheet points to these branches and includes a valid example.
The advertised item schema refuses any other tool name (`-32602`
`invalid_arguments` at `arguments.calls[i].tool`, reason `invalid_enum`), and the
runtime refuses the whole batch before any member executes, as a tool error
naming the exact location, when the request exceeds its byte or depth bound
(`request_too_large`, `invalid_arguments` at `calls`), an id repeats
(`calls[i].id`), a member is not offered to the channel (`tool_not_available` at
`calls[i].tool`) or a member's arguments do not match that tool's own schema
(`tool`, `reason` and the precise field path, for example
`calls[4].arguments.limit`). No member runs after this refusal, and invalid
argument values are not echoed. Each member uses the same guards and path rules as its direct call. Batch
delivery can return smaller pages. Independent reads may overlap. The returned items always follow
the original request order. An inline `project_read` adds channel
read coverage just like a direct read; `project_git` retains its snapshot under
its `request_key`. A refusal of a member, such as a private path, is that item's
error in the standard shape.

Any failed or unrun member makes the batch incomplete, even when sibling reads
succeeded. The activity summary names each failed or unrun member and shows a
bounded recognized error code; when causes differ, it reports
`read_batch_multiple_failures` with the distinct safe cause codes. It does not
include member bodies. The separate, clipped `rawOutput` may still display
response bodies. Successful siblings remain usable results, but they do not
complete the failed reads. A repeated incomplete batch is counted at the
delivered read position: for a page within a long line this includes the
returned column. Changing only member labels or nested request keys does not
reset that guard.

A page of a file that this channel already read in the same exact file state
(same offset, column, limit and `line_numbers`) is answered without its content:
`unchanged: true`, `unchanged_since`, the line range, `start_column`, `next_offset` and the
coverage fields. The coverage recorded by the first read stands and nothing is
written. Pass `force_full: true` to receive the content again, for example after
the conversation context was reset. Any change of the file (hash, size or
timestamps) returns the page in full.

On the first direct repeat of an unchanged whole file that fits one page,
the channel suggests reusing the earlier read while it remains current.
The suggestion leaves required rereads in place. Unchanged pages and line
or column continuations do not count toward the prompt to batch direct reads.

To continue text paging, copy `next_offset` into `offset` and `next_column`
into `column`. A null column starts at character one of the returned line.
An integer column continues a split line. Before the first Git commit,
`project_git` diff shows tracked working-tree contents against Git's empty tree
and identifies the baseline in the returned command arguments.

An MCP cancellation names an exact request ID on the same connection. It
skips a queued independent read or batch, or suppresses a started read's reply
once that read settles. A `read_batch` runs on the independent read lane
(concurrently with a waiting command) only when every member is itself an
independent read: an unprotected, project-relative `project_read` or another
read that needs no owner decision, which includes this channel's own retained
output (`read_large_output`) and recovery capsule (`read_capsule`). Any other
member (a protected or absolute path, `command_status`, which imports unobserved
command outcomes, or `project_git`, which is a supervised command with receipts)
keeps the whole batch an ordered barrier. The broker bounds read-ahead, so cancellation behind
a full queue can be delayed. Clients that time out locally must send the
cancellation for Cortex to observe it.

Arguments are declarative JSON, not expressions or references to prior results.
Writes, command launches, questions, submissions, access/scope/escalation
requests, availability probes (`check_preflight`), external calls, publishing,
lifecycle actions and recursive batching are not batchable.

A batch defers images from `read_source` and `project_read` without failing
other reads. The item reports `status: "deferred"`, the
`image_requires_individual_read` reason, and image metadata (hash, byte count and
MIME type). Call that tool directly with the same arguments to receive the image.
There is no `large_output_id`, and the metadata grants no write or review coverage.

## Bounds and delivery

Gateway discovery and native `tools_discover` derive the batch's member schemas,
paging guidance and examples after the final channel capability filter. A
restricted channel receives only its offered members, with each member's exact
direct argument schema. The mechanically rendered Codex supplement uses that
same native catalogue. Required predecessor reports still need direct report
reads, including their continuation pages.

The bundled graph search also states its name-pattern constraints in the tool
description, so code mode can see them when it lists only names and descriptions.
The full property descriptions retain the same constraint.

Argument contracts and units live in the advertised schemas. Current limits:

- Discovery previews: at most 50 entries and 16,384 compact UTF-8 bytes per page;
  descriptions preview at most 160 Unicode characters with an explicit flag.
  Cursors bind channel/owner and catalogue digest; changed offers invalidate them.
- Exact schemas: at most 32,768 compact UTF-8 bytes inline. Larger complete
  records defer through existing owner-private retained output; above 1 MiB fails.
- Batch: 1–8 members, unique case-sensitive item identities; at most 32,768
  compact UTF-8 request bytes and 16 container levels.
- Native data objects: at most 6,144 compact UTF-8 bytes inline per item and
  65,536 bytes for the structured batch envelope (above it the batch is the
  `result_too_large` tool error). The batch measures the native result before
  applying any direct-call deferral. Cortex retains larger item results up to
  1 MiB as owner-private output and marks the item `deferred` with its `large_output_id`,
  `byte_count` and `result_sha256`, readable with `read_large_output`. A result
  above 1 MiB is a `result_too_large` item error. A `read_large_output` member
  fits a source-byte prefix
  to the inline result budget, accounting for JSON escaping and encoding. It
  stays inline and does not retain a second copy, even with the default limit.
- Five seconds is a monotonic admission budget, not an interruptible read timeout.

Each member observes the state available to its own read. There is no shared
transaction or point-in-time snapshot. Each native read
retains its task/owner binding, authorization and cursor semantics. A native
`next_cursor` or `next_offset`, failure, encoding or truncation flag remains
inside that item's result. For retained output, read `chunk` using each page's
`encoding` (UTF-8 or base64). Append the decoded bytes in order. With the same
`large_output_id`, pass `next_offset` as `offset` to another direct or batched
`read_large_output` call until the offset is null. A null offset ends traversal;
a final page starting after offset zero does not claim whole-output coverage.
The caller can compare the assembled bytes against the original byte count and,
for a deferred item, the original result hash. Fitting the page does not hide an
underlying truncation or integrity failure. For indexed native command logs,
`integrity_verified` covers the blocks that supply the returned page. Legacy
native logs retain full-file verification on each read. The tool accepts byte
offsets up to 9,007,199,254,740,991.

Every member retains its id/tool and `ok`, `error`, `deferred` or `not_run`
status; an `error` item carries the member's structured error (`code`, `field`
when known, `hint`). The envelope's `executed_count` includes every member that
ran. Its `returned_count` counts inline `ok` results and `deferred_count` counts
all deferred items, including images. Read a large result with its
`large_output_id`. For an image, call the original tool directly. Only an `error` or
`not_run` item makes the batch incomplete and the outer MCP response an error
(`isError: true` with the full envelope); successful siblings are
still usable evidence, never proof of the failed item. Complete describes batch
delivery, not complete document coverage or successful underlying command output.
The Workspace activity row shows pages with a continuation and deferred results
as more to read, not as failures. If other members failed or did not run, the
expanded row names those members separately. Follow each member's continuation
or retained-output reference in the tool response; the activity preview is not
a continuation receipt.
A deferred `project_read` adds no coverage and omits the coverage fields from
the retained page, which also carries `coverage_recorded: false`. A batched read of a binary file
(returned by identity only) records hash-bound coverage like a direct one. Fetching that page with `read_large_output` does not change
coverage. For a write precondition or review coverage, use `project_read`
directly or request smaller inline pages.

## Authority, cancellation and evidence

Batch discovery derives its member list and retained-output paging advice from
the final channel catalogue. It never recommends a removed batch member.
Required predecessor reports and required report sections use direct
`read_report` calls, including continuation pages; only optional reports may be
batched. The batch's corresponding member schema carries the same restriction.

These two tools require current channel/owner authority. The channel's exact
identity (task, attempt, owner epoch, role, profile, stage) is rechecked before
and after every member; a channel that is no longer current aborts the batch as
a named `-32001` refusal and withholds all accumulated bodies and references. An
authority refusal of a member does the same. A member's ordinary failure is that
item's error only.

Cancellation is cooperative through observed authority changes and
engine/process teardown, not preemption. Disconnect/crash can leave executed
reads or retained outputs without a delivered response. Retry means a fresh read,
not replay or batch resumption.

Read-only describes the requested operation: deferred items write retained
output. The native runtime keeps no per-read delivery observation for reports,
for a batch or a direct call, and emits no batch audit events. Display history summaries keep paging and status separate from the bounded,
redacted Input and Output previews; they are not the full tool response.

## Examples and measurement

First recover the current schema, then submit only independent, already-known
references. The names below are literal fixtures, not actual retained identities:

```json
{"name":"read_batch"}
```

```json
{"calls":[{"id":"report","tool":"read_report","arguments":{"report_id":"<report-id-from-list_reports>","limit":1000}},{"id":"sources","tool":"list_sources","arguments":{"limit":1}}]}
```

The first object is for `tools_discover`, the second for `read_batch`.
Discovering references and reading them are dependent steps: do not invent a
substitution language inside one batch.

The former benchmark script (`cortex_read_api_benchmark`) was removed. A serial-only client can replace three
independent read round trips with one batch, or two calls with initial schema
discovery. Native Codex exec already combines independent calls in one model
turn. The ordinary bootstrap catalogue is unchanged and two new tools add
startup payload. JSON bytes and illustrative round trips are **not measured
live token, latency or cost reductions**.

## Live CLI qualification

For a live check, use a fresh disposable project, exact stamped package identity and fresh host/ACP/task/owner/assignment/attempt/session bindings.

Exercise exact discovery versus individual tools/list; allowed read parity and
native cursors; forbidden command/write/external/recursive preflight with zero
members; mixed missing-reference errors; deferred bytes/hash and owner isolation;
and observed authority loss/admission-budget behavior. A race passes only when
bound events establish its interleaving. Retain incomplete/unobserved cases as
unverified. Inspect complete paged metadata/events and native configuration
confirmation, not an opaque host id alone. CLI covers protocol/runtime behavior,
not rendered GUI behavior. Independent review and final verification remain
runtime-owned.

## Executable public evidence

The no-paid real-stdio fixture, the live assertion CLI and the outcome-assertion script (`cortex_read_api_fixture`, `cortex_read_api_live_assert`, `cortex_qualification_assert`) were Python tools; they were removed on 2026-11-16 without replacement. The matrix below can still be exercised by hand in an owner-requested live CLI case, but nothing shipped asserts its result, so each row is read from the retained evidence and a row that cannot be read is reported as unverified, never as passed.

For a live CLI case, use one writing worker in a new disposable project. First make the public expected report file as `required_first_line + "\n\n" + "# Public fixture\n" + "λ" * 3600 + "\n"` **before** publishing/reading it. Preserve it as `public-read-api-report.md` directly in the disposable project, outside private storage. Use the advertised tool schemas and the following small matrix; every call needs a unique actual MCP request identity:

| Assertion | Calls / independent expected value |
| --- | --- |
| Exact schema and catalogue | Discover `read_report` by name; catalogue with limit 50. Expected effective records derive from the stamped checkout and the exact worker role/stage. |
| Malformed discovery | Name `read_report` plus limit 1. Expect the exact incompatible-limit field/expected/correction, not merely an error flag. |
| Native and successful batch | Through `command_run`, run `printf 'Cortex public fixture v1: λ\n'`. Retain its real receipt/output ID. Read that ID individually with limit 1000 and in one batch item `public`. Expected literal UTF-8 bytes are fixed independently. |
| Mixed / rejected | Add item `missing`, reading `lo_000000000000` with limit 100; expect a native item error beside the unchanged public result. Separately add item `forbidden` with tool `command_run` and empty arguments; expect schema rejection and zero member executions. |
| Deferred and retrieved | Read the public report individually with limit 12000; then as batch item `deferred`. Compare the native canonical hash/bytes and public file content. Retrieve the actual deferred ID individually with limit 16000; compare the exact canonical JSON bytes and require no batch report-delivery observation. |
| Real check / mandatory review | Make a tiny real project edit (for example change disposable `qualification.txt` from `pending\n` to `qualified\n` after reading it). Run an exact byte assertion through `command_run` and attach that same attempt's returned receipt to its passed check. The runtime, not execution QA, supplies the independent review. |

Expected schemas/catalogue come from the selected worker role/stage, never the first matching reply. Authenticated coordinator/reviewer/other-attempt reads in the same snapshot are other-actor observations, not worker evidence. Fresh repeated idempotent worker reads are allowed, not deduplicated: every selected occurrence must independently satisfy exact binding and expected semantics. Duplicate observations, reused request correlation, foreign/unbound identities or one wrong/error/withheld/truncated/incomplete occurrence block the matrix even beside a correct reply. Missing required shapes also fail. Checkout schema parity is not live process build attestation; establish current-build adoption separately before the case.

A missing client-dispatched malformed call, unsupported native cancellation interleaving, absent binding, failed/ambiguous/replayed/truncated/pending evidence or an unexpected catalogue/page size is a concrete blocker. Do not relabel it passed or spend repeated paid calls trying to manufacture the signal. This matrix does not qualify GUI rendering, costs, latency or unobservable host actions.

Codex and Claude use the same model-facing `tools_discover` call to find Cortex tools and inspect an unfamiliar input schema. The engine's MCP client still obtains its initial registrations through the protocol handshake. An invalid argument response names the schema field and the failed constraint. For an atomic edit that fails to match, the field identifies the replacement in the ordered array.

A supervised `command_run` that continues beyond five seconds after its launch handshake returns its reference and a pending state. The original channel can use `command_status` while continuing other work. An identical request key refers to the same command. Only the settled record supplies the final exit or failure.

Workers can use `command_wait` for a running command from their own attempt and
end the turn. The runtime waits for the supervisor, reads the retained outcome
and continues the assignment. If it loses the command monitor, it checks the
supervisor's finished receipt before continuing. A later `command_status` or
`command_wait` can recover the same receipt when its monitor is gone. No worker
status loop is needed. A host command
started through `outside_command` can opt into this behavior with `allow_wait`.
After a synchronous `outside_command` has settled, the same task and channel can
read its exact recorded reply through `command_status` even without `allow_wait`.
This does not admit a wait for an unfinished synchronous command or launch a new
command; failed exits and unknown outcomes remain failed or unknown.
If the worker reply is still pending when its budget expires, Cortex returns the original request key and delivers the terminal receipt in a continuation of that assignment.
The original host permission applies to the foreground process. A failed exit,
cancellation or lost outcome stays visible. An execution with an unknown
outcome is never automatically run a second time to obtain a receipt. If a pause or restart ends the worker session, recovery retires its open or undelivered command wait. A replacement worker for the same node and revision receives the original command reference and recorded outcome in its recovery context.

If stdout or stderr remains open two seconds after the host command exits, the
runtime freezes the main output and records `output_complete:false`. It signals
the command's process group and observed descendants, then gives the pipes one
more second before closing them and releasing command scratch. Any output
received in the last window goes to a separate, hash-bound `late_output_id`
diagnostic capped at 1 MiB. `read_large_output` reports
`late_output_incomplete` if a pipe still held open or `late_output_truncated`
if the diagnostic exceeded its cap. A command that fails preparation or spawn
settles with `launched:false` and a cause.

The no-paid native service probes cover completion of the foreground process
and recovery after a service restart. They require the command backend on the
test host. Run them sequentially from the checkout.

```sh
umask 022
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --test native_desktop -- command-wait-probe
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --test native_desktop -- command-wait-restart-probe
```

## Waiting for an external job

An execution or review worker with project read access can use
`external_job_wait` to observe an existing job's status file within its bound
checkout. After a waiting response, the worker ends its turn. The runtime
performs the bounded checks and continues the same assignment with its
observation. An identical retry returns the current retained state. The wait leaves
unrelated work running and grants no authority to start, restart, or cancel the job.

Plans that depend on an external run should identify a status producer that can
publish updates while the worker is idle. Use a read-only assignment for passive
monitoring and keep notes in its private report. It takes no checkout write
reservation, so an independent review can proceed while the run continues.
Choose a status source outside the review's inputs. A status file whose updates
change the review's bound snapshot can still invalidate a verdict.
`timeout_seconds` is the length of one observation window. While each probe at a window's
end still reads the job as `running`, the runtime opens the next window itself, without
waking the worker or creating a new assignment, up to the overall deadline:
`overall_timeout_seconds` (default 6 hours, at most 24 hours, never below the window),
counted from the request and reported as `overall_deadline_ms` with the `renewals` count
in the receipt and the retained wait. The worker resumes only on a terminal record, a
failed or unconfirmed (pending) probe at a window's end, or the overall deadline.
Workers do not poll with `sleep`: `command_run` refuses a command that only sleeps or
sleeps longer than 60 seconds (`long_sleep_command_refused`, directly, past `env`/`timeout`
wrappers or inside an `sh`/`bash` script) and points to `external_job_wait`.
### Long jobs: the watch form

A job that runs for hours or days does not need a live engine session or an hourly model
turn. An execution worker (not a review worker) passes `watch: true` and ends its turn
after the waiting reply. `timeout_seconds` is not used; `overall_timeout_seconds` is the
safety deadline (default 7 days, at most 14 days, counted from the request), and
`stale_after_seconds` is the staleness limit of the status source (default 600, 120 to
86400).

The status file must be written by the job itself or by a producer that runs
independently of the worker's attempt (the job's own service, scheduler or CI). The
runtime ends every process a `command_run` or `outside_command` started, `setsid` and
`nohup` descendants included, when the command or the attempt ends, so a monitor loop the
worker starts itself stops writing once its turn is over. There is no supported detached
command; the stale wake below covers a producer that died.

- **Parked, not live.** After the turn ends the runtime ends the engine session and parks
  the node: no session, no slot, no claim. The node returns to pending, the scheduler holds
  it, and the wait records `EXTERNAL_JOB_WATCH_PARKED`. This is not a lost worker and not
  an ordinary retry: the `ASSIGNMENT_RETRIED` record (`reason` `external_job_watch`) is
  marked as an owner-wait continuation, so no retry budget or quality count includes it.
  An isolated checkout stays bound and is re-bound to the next attempt.
- **Runtime prober.** The service, not a session, reads the status file from the
  checkout the watch recorded, with the same bounded artifact reader as a live wait, about
  once a minute. Only a changed observation adds an event; unchanged reads update the
  retained checkpoint. The schedule is stored, so a restarted service finds the same watch
  and keeps probing. An owner pause holds probing; a stop, a cancelled task or a plan
  revision change retires the watch.
- **Wake.** A pending (unconfirmed) or running read never wakes the worker, at any
  duration. The wait ends on a terminal record (`success`, `failure` or `error`), a
  changed status (after the first confirmed `running`, a read that is no longer running,
  outcome `changed` with the previous and observed states), a stale status source, or the
  safety deadline (outcome `deadline`). A job that never reports before the deadline wakes
  with `deadline`.
- **Stale source.** The prober also reads the time of the newest matching record: its own
  `ts`, `timestamp`, `time`, `updated_at`, `observed_at`, `observed_utc` or `at` field
  (RFC 3339 or epoch seconds or milliseconds), otherwise the file's modification time.
  When a pending or running source is older than the staleness limit, counted from no
  earlier than the parking, the watch wakes with outcome `stale` and reason
  `status_stale` and records `EXTERNAL_JOB_WATCH_STALE`. The fresh attempt checks the job
  directly. The limit doubles after each consecutive stale wake for the same node
  and revision. After three such wakes the next stale reading alone keeps the
  watch parked. Cortex records `EXTERNAL_JOB_WATCH_POLLING` and shows one notice
  per watch with the deadline. The service keeps reading the status file once
  a minute. A changed or terminal status, probe failure or the original deadline
  still wakes the node. Other work can proceed. A non-stale wake resets the count.
- **Resume.** The wake releases the node (`EXTERNAL_JOB_WATCH_WOKEN`); the scheduler starts
  a fresh attempt of the same node. Its brief carries `external_job_watch_continuation`
  with the retained outcome and last observation. The status is the producer's stated
  state, not verification.

When the overall deadline is reached, the live read-only worker can open another
window for the same status path and run using a new request key. Reusing the
earlier key returns the earlier receipt. When the source is missing or depends
on the worker polling it, establish a compatible publication route before
assigning a passive wait. An in-progress observation alone does not establish a
failure or justify reassigning the same monitoring work.

A producer can publish a JSON object of up to 64 KiB atomically or append
LF-terminated JSONL records. Each record identifies the run and declares it
running, successful or failed. Cortex searches for the latest matching record
within a bounded JSONL tail. Missing, incomplete or unmatched evidence leaves
the job unconfirmed. Malformed complete evidence ends the wait with an error.
The overall deadline ends the wait without establishing the job's result. A producer's declaration is an
observation and cannot count as a passed Cortex check.

Workspace Conversation and the worker detail can display the run identifier,
last observation and, while the wait is active, the next check and deadline.
Recovery retains the wait's identity. If the original worker session has ended,
the service does not deliver the old continuation to another session.

## Multiple tool calls in one turn

An engine can send several ordinary MCP `tools/call` requests before it receives
the first reply. Cortex matches each reply to its JSON-RPC request ID. A client
can, for example, request two known source files through independent calls or
combine them into one `read_batch`. Individual replies can become available
in completion order. The batch always returns a single ordered array.

Cortex limits the number of concurrent reads and orders operations that require
exclusive access on the same connection. It authenticates the calling channel
and applies the tool’s existing authorization. Engines decide when they have
enough information to send multiple requests. If an engine waits for each
reply, the transport cannot infer the next tool or its arguments.

## Tool rows are never empty

A collapsed tool row in the Conversation, in a worker page and in Work details shows its target (a path, a command, a report) after the icon. A call with no target shows its readable name instead: the role and MCP prefix are removed and underscores become words (`mcp__codebase-memory-mcp__search_graph` reads `Search Graph`). The shared helpers are `readableToolName` (workspace-domain) and `stepWords` (workspace-ui).

In the web UI, Conversation and worker activity count distinct recorded file
paths separately from read operations. Four reads with no recorded paths show
`Performed 4 reads`. Four distinct file paths show `Read 4 files`.

An OpenCode Code Mode script can contain several calls. Each collapsed call
uses one line, with an ellipsis for a long target. A question mark identifies
a call found only in the script. Expand the script with a click, Enter or
Space to see the action names, retained targets and `Unconfirmed` labels.
The outcome belongs to the whole script. Only calls linked to runtime events
contribute to the script’s activity totals. The service records successful
project reads [separately](../observability/index.md#bounded-acp-event-projections).

## Tool paths are shown from the project root

Every path a tool row draws (Conversation tool groups, worker activity, Work details, batch members, recorded edits, and paths embedded in a command or title) is shown relative to the project root, with no leading slash or project prefix; the project folder itself reads `.`. The roots are the task's checkout, the project folder and every worktree of the project, the longest first. A path outside all of them, a prefix-sibling folder (`/proj-other` next to `/proj`) and any path when no root is known stay as recorded. Recorded output is never rewritten, and a row's tooltip keeps the full path. A very long path is shortened from the middle, keeping its first folder and file name. One helper (`packages/workspace-ui/src/project-paths.ts`) serves every place, so they cannot disagree.

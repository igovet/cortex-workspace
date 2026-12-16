# Gotchas

> Historical record. Module, test and script paths in this page that name `.py` files, `src/`, `tests/test_*.py` or the former Python scripts refer to the former Python runtime, which was removed on 2026-11-16; they are kept as dated history, no longer exist in the checkout and are not current commands. The behavior statements are unverified against the Rust runtime unless a Rust source path is given.

## Conversation dock and the Latest band

The feed's scroll box must end at the top of the dock. The dock anchors **Latest**
at `bottom: 100%`, so the band covers the bottom of the feed without changing its
scroll height. Keep pinned decisions inside the dock: placing one between the
feed and the dock puts it under that band when the reader scrolls up. Measure
that state with the [rendered layout geometry gate](verification.md#cortex-workspace-local-slice-checks-no-paid-plus-container).

The feed controller mounts the Latest button when following pauses. Its base
style must display it whenever mounted because production CSS chunks can load
in either order. Run `node packages/workspace-ui/test/feed-scroll.mjs after latest`
to check wheel input, pointer hit testing and the return to the bottom in task,
sprint and worker feeds, task side chat and questions about a saved result.

The virtual history measures its rows in a ResizeObserver and applies their
heights in the next animation frame. A synchronous update changes the observed
feed container during the same delivery and WebKit reports undelivered
notifications while a worker streams text. Run
`node packages/workspace-ui/test/feed-scroll.mjs after resize` to check the
error count and bottom position in both the conversation and worker feeds.

## New drafts and existing owner questions

The client confirms a new draft's saved board membership before showing it.
When a contiguous sequence of changes only adds drafts without executions, the
client keeps the owner questions it has already read for existing executions.
The confirming board must match the generation and sequence reached by those
changes. A newer board, an incomplete initial read or a stream gap requires a
fresh read of the questions.

## Final disclosure ownership

Only structured `not_verified` supplies the runtime's gap section. Matching just
the literal localized heading misses aliases such as "Что не проверено" beside
"Не проверено". Deleting a matched section can also discard unrelated context.
Both final-answer submissions therefore refuse recognized authored disclosure
headings when the structured list is nonempty; correct the text while retaining
all gaps and blockers in that list. The guard covers common English/Russian
headings and Markdown formatting, not arbitrary semantic equivalence. Code and
quoted examples stay untouched. Stored history is never rewritten.
See [final disclosure rules](../features/task-lifecycle/index.md#runtime-composed-synthesis).

## Shared-cache hardlinks in tool environments

Development/Auto writing-worker commands detach granted external hardlinks before
granting writes, so tools can replace a uv `.venv` or pnpm `node_modules` without
writing through project aliases to shared-cache files. Guarded and engine launches
retain the old read-only demotion; changing command preparation does not remount
an already-running engine. No owner's other project is rewritten.

The first writer command may copy up to 2 GiB of logical alias bytes and has a
60 s cooperative deadline (blocking filesystem calls can take longer). Reflinks
avoid full data copies when supported. Limits, source changes or I/O failures
stop preparation without launching the command. Atomic per-file replacements
preserve complete package contents and file metadata; interruption can leave
mixed inode identities, not half-written package files, and the next scan resumes.
This is not whole-tree rollback. Normal failures remove the temporary; a crash
can leave a hidden `.cortex-unlink-*` file beside an intact original. Log records
contain counts, bytes and elapsed time only. Persistent preparation is fenced by
the command's started receipt: failure after it starts cannot replay under the
same request key; resuming needs a fresh authorized command. Large environments may require
owner-managed independent copies; do not bypass a refusal or modify shared caches.
See [contained execution](../features/permissions-and-containment/index.md#git-and-tool-state).

## Partial reads must never authorize a whole-file overwrite (2026-10-08)

- **The incident.** Production session b91db2c4 (another project, 2026-10-08)
  grew a research file correctly through about fifteen appends by twelve
  workers, from 15,153 to 61,472 characters. Then two workers each read one
  *page* of the file with `project_read` offset/limit, added their entry to
  that page and passed the page as the complete `project_write` content. The
  page's `sha256` was the digest of the whole file, so the optimistic-concurrency
  check passed. The file shrank to 2,909 characters (about 59,500 lost), and a
  later write lost about 5,000 more. The receipts reported no shrink. The
  root cause is not recorded in this document; the pre-loss text is recoverable only
  from worker transcripts, and this change does not restore it.
- **Root cause.** A partial page's `sha256` identified the whole file, and
  `project_write` treated any matching digest as authority to replace the file.
  Nothing compared the new size with the old one, and no read had to cover the
  file. Claude sessions have no native `Read`, `Edit` or `Write` alternative
  (`CLAUDE_GATEWAY_ALTERNATIVES` in `src/cortex_runtime/engine/claude_adapter_acp.py`),
  so the Cortex file tools are the only write path there.
- **Current guards** (`src/cortex_runtime/orchestration/project_files.py`,
  `src/cortex_runtime/orchestration/gateway.py`):
  - Text reads page by 1-based line (`offset`, `limit` up to 2000 lines,
    `line_numbers` on by default). A result stays under 24,000 bytes. A line
    longer than 2000 characters ends its page in `truncated_lines` with
    `next_column`; continuing it with `offset` and `column` returns the rest, and
    the line counts as read once all of its segments were returned in order.
  - Coverage belongs to one channel and one digest. Ranges of non-truncated
    lines accumulate across pages only while the digest is unchanged, and only
    digests and ranges are stored, never file bodies. `full_content_sha256`
    appears only after complete coverage; a partial page's `sha256` is identity
    only.
  - `project_write` of an existing file needs that complete coverage and the
    matching digest. A hash supplied by hand, a partial page's hash, or
    `absent` for an existing file is refused. Creation still uses `absent`.
    A shrink is shown in the receipt (`drastic_shrink`, previous and new bytes
    and lines) and is not refused on its own.
  - `project_edit` applies 1 to 64 ordered exact `old_string`/`new_string`
    replacements atomically. Any prior text read on the channel with an unchanged
    digest is enough. Each `old_string` must match uniquely unless `replace_all`
    is true. An append replaces a unique tail anchor with itself plus the added
    text. If any edit fails, nothing is written. The receipt carries a bounded
    diff.
  - Every successful write or edit replaces that path's coverage on the channel
    with the bytes it just wrote, so the channel can edit its own result again
    without re-reading. That coverage is complete only after a full write or an
    edit of a completely read file; anyone else's later change is still a stale
    read.
  - The write path fsyncs the temporary file before the rename and the parent
    directory after it. `src/cortex_runtime/engine/fs_bridge.py` does the same
    for engine-side file writes.
- **Rules for writers.** Use `project_edit` for any partial change. Before a
  `project_write`, read every page, continuing each truncated line with
  `next_column`. Never reuse a digest from a partial page, from another
  channel, or from a locally computed hash.
- **Known limits.**
  - A line over 2000 characters needs one page per 2000-character segment
    before it counts toward complete coverage; until 2026-11-20 such a line
    could never be read completely, so a reviewer could not cover a changed file
    containing one (for example a JSON ledger) and `project_write` could not
    replace it.
  - The session that wrote this note ran an earlier build: its `project_read`
    still paged by character offset, and its advertised tools did not include
    `project_edit`. The guards above are verified against source and the
    focused tests in `tests/test_project_file_tools.py`. No live run on the
    current build has been recorded.

## Nested user namespaces are not a lifecycle-test dependency

Historical (commands now use Landlock, which creates no namespace and needs no
bubblewrap): a correctly
enforced host policy could deny a second namespace inside Cortex's old sandbox. A lifecycle test then used to end in WAITING_USER instead of
COMPLETED because its verification command could not launch. Test-only launch
seams now execute those checks without nesting; production still requires its
sandbox. Tests that need a real confined command probe once and report a
Landlock-less kernel explicitly, not as a pass; see
[verification](verification.md#running-the-suite-inside-a-runtime-sandbox).

The same denial stops a live desktop candidate launched from a worker's
`command_run`: the candidate cannot create its own mandatory sandbox there, even
with `apparmor_restrict_unprivileged_userns=0`, because Ubuntu's
`bwrap-userns-restrict` profile confines everything bubblewrap starts. Launch such
a candidate through the consent-backed `outside_command` (or a container), not by
weakening host AppArmor. A `command_run` receipt whose output shows the refusal
carries a `nested_sandbox` hint; see
[permissions and containment](../features/permissions-and-containment/index.md).

## Claude adapter auto-update can outrun delivery registration

A background engine auto-update can install a new `claude-agent-acp` adapter version before Cortex has an exact instruction-delivery registration for it. Do not assume the newest installed version is qualified: discovery now falls back to the newest registered install, and pruning preserves registered installs rather than removing them as old versions. If no registered install exists, diagnostics report the actual unsupported version and critical-role dispatch refuses it before launch. This is a delivery qualification guard, not evidence of effective tool enforcement. An owner-requested Desktop run on 0.88.0 (2026-10-08) observed a resumed scenario complete with real model turns, but that bounded, not-clean evidence does not establish native-tool enforcement (Desktop evidence). See [Claude adapter evidence](../features/claude-engine/index.md#current-support-0880-2026-10-08).

## O1/O2/W2: installed-client label humanizing, orphan question-card update, and an over-broad wire-trace .git gate (2026-10-07)

- **O2: a generic "Tool call" row appeared right after an answered question/question-batch card and never went away.** The question card's `toolCallId` (`cortex-question:*`, `cortex-question-batch:*`) is only ever carried inside `session/request_permission` params -- it is never announced as its own `session/update` `tool_call`. Both call sites now skip that update entirely -- the host retires the form itself once its permission is denied. Defence in depth: Regression:
- **`--wire-trace` never activated when `$HOME` itself was a Git checkout.** `wire_trace.py`'s `_gate`/`WireTrace._directory_fd` walked *every* ancestor of the trace directory for a `.git`/`.cortex` marker, including `$HOME` and everything above it -- a developer's own checkout living under their home directory silently disabled tracing with no daemon-log trace of why (the refusal went only to the runtime's own stderr). Regression:

## O3/W3: a mandatory `server/discover` probe and an over-broad trace-viewer `.git` gate (2026-10-07)

- **O3: Claude Code 2.1.285 sends a `server/discover` JSON-RPC request on
  every Cortex MCP channel before `initialize`, and MCP protocol revision
  2026-07-28 (`modelcontextprotocol.io/specification/2026-07-28`) makes
  implementing it mandatory for every server.** `server.py`'s
  `_dispatch` answered it with the generic -32601 "Unknown method", which
  the installed client read as legacy evidence and fell back to the
  ordinary `initialize` handshake -- functionally fine, but a protocol
  error on every connection and non-conformant with the mandatory RPC.
  Cortex still speaks only the pre-2026-07-28 (stateful, per-connection
  `initialize`) wire protocol, so the handler must never claim a
  2026-07-28+ entry in `supportedVersions` (that would tell a modern
  client it can skip `initialize` and address this server statelessly,
  which it cannot do). `server/discover` now answers a valid
  `DiscoverResult` (`resultType: "complete"`, `supportedVersions:
  ["2025-11-25"]` -- the exact version `initialize` negotiates,
  `capabilities` identical to `initialize`'s, `_meta["io.modelcontextprotocol/serverInfo"]`
  carrying the same `name`/`version` as `initialize`'s own `serverInfo`,
  and `ttlMs`/`cacheScope` caching hints): "no modern evidence", so the
  client's own fallback logic proceeds straight to `initialize` exactly as
  before, without round-tripping a protocol error. Session/auth semantics
  are unchanged: the reply carries no channel state and grants nothing by
  itself. Regression: `tests/test_stdio.py
  ::test_server_discover_answers_before_initialize_without_an_error`,
  `::test_server_discover_is_advertised_in_the_unknown_method_message`.

## F1/F2: schema-compatible post-result release and attributed advisory skill hints (2026-10-07)

- **Historical Python behavior: a post-result release did not require recreating an existing store.** For current Rust behavior and compatibility, see [coverage and interrupted turns](../features/token-and-plan-usage/index.md#coverage-and-interrupted-turns). The first F1 patch added a `released_after_result` usage basis, which existing SQLite CHECK constraints reject. That approach is removed: `EngineSessionManagerAdapter.prompt` keeps `basis='unknown'` when no real engine figure arrived, and records `failed=0` plus `stop_reason='released_after_result'` when the exact attempt already published its result before teardown raised. Real `engine_reported` counts remain intact. Both fresh and existing stores use the original basis vocabulary; no table rebuild, format bump or manual recreation is needed. `usage_summary` derives `released_after_result_calls` separately from genuine unknown calls using these existing columns; token metrics still report unavailable when no call supplied a real figure. Release-only cards render no token alarm, but normal unknown calls and failed rows (even with the same stop reason) still count as unavailable. This is a presentation distinction, not evidence that the call was free. Historical unmarked rows remain unchanged and unknown. Regressions: `tests/test_usage_accounting.py ::test_release_usage_reopens_pre_fix_store_without_schema_migration` creates the table from frozen pre-fix SQL, reopens it, preserves earlier real usage and records the release successfully without changing the table SQL or format. `tests/test_observability_usage.py` exercises the adapter's release branch and real-reported preservation. `server/pipeline.test.ts` covers task/coordinator totals.
- **An advisory skill-gate hint on a `project_write`/`project_mkdir` receipt
  ignored attribution, charging a code-only worker for a sibling's
  unrelated docs edit.** `orchestration/gateway.py` calls
  `skill_gate.required_before_result_submit(..., advisory=True)` on every
  successful gateway write to build its early, non-error hint;
  `skill_gate.py`'s own `if not advisory:` guard only ever narrowed the
  observed shared-tree delta to this attempt's own paths
  (`attributable_changed_paths`) for the hard `result_submit` gate, so the
  advisory hint always used the *whole* shared-tree delta -- a parallel
  worker that only ever touched code still got hinted about
  `documentation-sync` the moment any sibling wrote `docs/**`/`README.md`/
  `SECURITY.md`, observed live on 2026-10-07 (
  `luna`/`sonnet` each made one extra `read_skill` call after `sol` wrote
  `docs/project/index.md`). `required_before_result_submit` now calls
  `attributable_changed_paths` in both modes, and advisory mode emits no
  hint at all (rather than one built from the unattributed delta) when
  attribution itself is unavailable (`no_declared_scope`) -- the
  `unobservable` observability event is still recorded only for the hard
  gate, not for a silent advisory skip. Regression:
  `tests/test_situational_skill_gate.py
  ::test_parallel_workers_do_not_inherit_each_others_documentation_gate`
  (flipped to assert no hint) and the new
  `::test_advisory_hint_is_attributed_like_the_hard_gate`. Since 2026-10-13
  the hint observes no tree at all: it uses only this attempt's own gateway
  write paths, which need no attribution (a per-write tree scan cost up to
  0.6 s on a large project); native edits count first at `result_submit`.

## G1-G8 fix-cycle low findings H1-H3, and two test-text drifts (2026-10-07)

- **A worker's first codebase-memory-mcp call failed on an unindexed
  workspace because the Cortex prompt asserted an unobserved fact.**
  `engine.unified_system_prompt.code_index_project_name` derives a plausible
  index project name from the workspace path convention alone, with no way
  for this runtime to observe whether that external server actually has the
  workspace indexed. `engine.session_manager.create_session` and
  `_opencode_prompt` used to call it and assert the guessed name as fact
  ("The index project for this workspace is `X`; use it directly"); when the
  workspace was not indexed, a worker's first `search_graph`/`get_architecture`
  call against that guessed project failed. Both call sites now always pass
  `code_index_project=None`, so the prompt instead always leads with the
  `list_projects`-first instruction (`attached_servers_section` still accepts
  an explicit, truly-confirmed name from a future caller that can observe
  one -- see its existing unit tests). Regression:
  `tests/test_unified_system_prompt.py::test_session_manager_never_guesses_the_code_index_project_from_path`.
- **H2's narrowed bare-scheme rule left every non-"bearer" authorization
  scheme leaking in full, and its own fix regressed into a worse leak.**
  The original narrowing of `observability.redact._BEARER` from
  `(?:bearer|token)\s+<8+ chars>` down to `bearer`-only stopped the "token
  handling" false positive, but a real `Authorization: token <credential>`
  header (or `Basic`/`Digest`/`Custom`/any other RFC 9110 scheme word) then
  leaked: `scrub_text`/`scrub_display_text` redacted only the scheme word
  (`Authorization=[REDACTED] <credential>`), and `StreamingRedactor` leaked
  the header completely (31 of 31 two-way chunk cuts), because its holdback
  only ever recognized the literal words `bearer`/`token`. The fix adds a
  dedicated, scheme-agnostic authorization-header rule (`_AUTH_HEADER`,
  S1 in the fix spec) that runs before every other credential rule: any
  `*authorization`-labelled key followed by `:`/`=` and either a quoted
  value or an optional scheme word plus its credential (with any
  `, param=value` continuation, e.g. `Digest`/AWS-style) is redacted as a
  whole, regardless of the scheme name -- `Authorization: Token X`,
  `Authorization: Basic X`, `Authorization: Digest a="b", c="d"` and a
  quoted `{"Authorization": "Token X"}` are all now fully redacted. The
  bare-scheme rule (`_BEARER`, S2) still narrows `token` to only a
  credential-shaped value (8+ chars containing a digit, no label needed),
  so "token handling"/"the token budget is 4096" remain untouched; a real
  `token`-named credential is still also caught by the `key=value`/
  `key: value` assignment rule (`_KEY_VALUE_SECRET`, extended with a quoted-
  key form so `{"token": "X"}` is caught too) or the "token is/was X"claim
  rule (`_SECRET_CLAIM`). A new known-token-format rule (`_KNOWN_TOKEN`)
  redacts GitHub/GitLab/Slack/OpenAI/AWS tokens and three-part JWTs
  regardless of context. `StreamingRedactor._hold_start` now also holds a
  release point back whenever a completed match of any of these rules
  straddles it, or an open header/claim/key/scheme context extends to the
  end of the current line -- the streaming result is now identical to the
  whole-text result for every tested two-way chunk cut, char-by-char
  partition, and the one-chunk case, with `preserve_paths` both on and off.
  The gated developer wire trace (`observability.wire_trace.Redactor`) had
  its own instance of the same regression for free text: its `_ASSIGNMENT`
  pattern treated the authorization header's own scheme word (`token`) as
  the "value" to remember, so every later literal "token" in the same
  payload was globally redacted too; a dedicated `_AUTH_ASSIGNMENT` pattern
  now skips an optional scheme word and remembers only the real credential.
  Regression: `tests/test_observability_redaction.py` (`test_t1_*` through
  `test_t9_*`, plus the retained
  `test_scrub_text_never_redacts_the_ordinary_word_token_followed_by_prose`
  and `test_scrub_text_still_redacts_a_token_assignment_or_claim`),
  `tests/test_streaming_redaction.py::test_t7_streaming_partition_invariance_for_h2_cases`,
  and `tests/test_dev_wire_trace.py
  ::test_redaction_authorization_token_header_free_text_preserves_ordinary_token_word`.
- **Historical Python behavior: a successful worker could still show "Tokens unavailable".**
  The Rust driver records an unknown prompt when the final reply is lost,
  without invalidating the result. When this exact attempt had
  already published its `worker_result` (its `result_submit` was accepted)
  and the runtime then tore the engine session down mid-turn (the
  surviving in-flight `prompt()` call sees the resulting `EngineTurnFailed`,
  e.g. `released_mid_turn`/`transport_eof`), `delegation.live_adapters
  .EngineSessionManagerAdapter.prompt`'s `finally` block always recorded
  that call as `failed=True`/`basis=unknown` -- the runtime ending an
  already-successful call is not the same thing as that call failing. The
  `finally` block now checks `task_events` for a `worker_result` row
  matching this exact `attempt_id` before writing the usage row, and
  records `failed=False`/`stop_reason="end_turn"` when one is already
  there. Regression:
  `tests/test_observability_usage.py::test_release_after_accepted_result_is_not_recorded_as_failed`.
- **Two tests asserted stale text instead of the behavior a prior fix cycle
  intentionally changed.** `tests/test_error_help.py
  ::test_an_uncertain_outcome_is_never_reported_as_rejected` still asserted
  the old generic storage-failure wording ("identical retry fails the same
  way") that G2 deliberately replaced with the precise keyless-vs-keyed
  retry semantics in `contracts.error_help` (see that function's own
  docstring); the test now asserts the new wording. `tests/
  test_acp_elicitation.py::test_elicitation_not_advertised_uses_text_fallback`
  asserted the text fallback's first chunk started with the bare question
  text; G6 added the numbering the client's own `/cortex-answer` command
  uses (`"1. Which environment?"`), so the test now matches on the
  numbered prefix.

## Paid desktop follow-up: registry, reports and routing (2026-10-07)

- **A detached registry inode is not a hardlink.** An atomic replace between
  open and fstat can produce `st_nlink == 0`. Owner-only regular-file reads now
  reopen by path up to eight attempts, validating each replacement. Hardlinks
  (`nlink > 1`), symlinks, wrong owner and unsafe modes still fail closed.
  Registry transactions compare serialized state and skip unchanged writes;
  merely validating a connection must not churn `connections.json`.
- **Report structure belongs in Markdown.** Conclusion, evidence, checks,
  contradictions, limits and next action are sections inside `report.markdown`,
  not invented report fields. The advertised schema recommends the owned-draft
  route up front for code blocks or reports larger than about 3 KB. This reduces
  fragile inline transport; it cannot repair engine-side malformed JSON.
- **Bare model IDs require uniqueness, not guesswork.** Recorded user requests
  can name an exact bare ID only when it is unique across enabled configured
  engines. One terminal prose mark is supported unless the longer token itself
  is a configured ID. Shared bare IDs grant neither route; plan previews explain
  the missing-engine ambiguity. Exact enabled identities now also accept direct
  means prepositions and a request verb anywhere in the same user message;
  labels keep local grammar, and negations/hard routing checks remain. See [routing identity rules](../features/routing-and-fallback/index.md#settings-only-routing).
- **A missing write parent is created, not refused.** Production session
  e37b655d (2026-10-07) refused `project_write docs/project/index.md` twice with
  an opaque `gateway_io_failure` (field `operation`) because `docs/project` did
  not exist; the worker only succeeded after guessing `project_mkdir`. Creating a
  file (`expected_sha256: "absent"`) and `project_mkdir` now create missing
  parents no-follow, after the private-path/grant/deny-write checks. Remaining
  refusals are precise: `gateway_parent_not_directory` (a file or symlink in the
  chain), `gateway_write_conflict` (a hash for a file under a missing parent),
  `gateway_path_exists` (mkdir onto a file or link). Regression:
  `tests/test_project_docs_write_access.py`.

## MCP error classes from session 471edd44 (2026-10-07)

- **Missing-path probes are observations, not failed actions.** A permitted missing
  path now returns `exists: false`, `sha256: "absent"` and `parent_exists` from
  `project_read`. Pass that SHA value directly to `project_write`, which creates
  missing parents itself. Private/escaping paths, links and real OS read
  failures remain refused. Do not turn a denied path into a creation attempt.
- **Keyless project mutations have stable identities.** `project_write`,
  `project_mkdir` and `project_delete` accept an omitted `request_key`; the runtime
  hashes operation plus payload, scoped to the channel, and identical retries
  reuse the retained effect receipt before CAS or deletion confirmation. Pre-effect
  refusals retain only their rejection event, allowing corrected keyless retry. A different
  payload is a new action. To intentionally repeat the same payload after an
  intervening change, use a fresh explicit key. Unknown effects still block replay.
- **Honest failed-check history must not silently end the worker.** An open failure
  now refuses `result_submit` with `open_failed_check` before publishing a report,
  recording a request/result or revoking the channel. The correction names the
  check/receipt, a bounded command identity and the actual gap of the relevant
  rerun. Keep the failed check and
  cite an exact later passing rerun, or intentionally submit
  `assignment_outcome: "failed"`. Correcting the check command itself changes its
  identity and does not close the original failure. A mistyped command line whose
  own output shows the check never started (usage, unknown-option or
  file-not-found error) is not a failed check, though: do not cite it, cite the
  corrected command's receipt and describe the mistake in the report. A Codex
  worker on 2026-10-07 instead cited `generate_agent_profiles.py --check` (exit 2)
  and failed an otherwise verified assignment. Once cited, it can no longer be
  dropped (next entry). Accepted receipts include
  `node_status`; this is not task acceptance. A supported invocation mistake can now be superseded by an explicit `command_correction`, which keeps the failed receipt as `superseded` history and never passes the original argv (see [check history](../features/orchestration/index.md#check-history-and-current-outcome)).
- **Read-then-`BEGIN IMMEDIATE` on one connection is a lock trap.** A SELECT before the write lock is a read-to-write upgrade. Under contention SQLite fails it at once with `database is locked` (`SQLITE_BUSY_SNAPSHOT`), ignoring the busy timeout. Write paths take the lock first through `Store.immediate_write`, whose body must be replayable.
- **Correlated event-JSON lookups stall the write lock.** The writer-holdings query checked each node's released event with a correlated `NOT EXISTS` over `runtime_events` JSON, evaluated for every access request and scheduler pass inside `BEGIN IMMEDIATE`. It took 6-8 seconds on a copy of an affected store. The current form is a decorrelated, NULL-safe row-value `NOT IN` anti-join with the additive indexes `runtime_events_type(type,task_id,id)` and `capacity_by_attempt(attempt_id)`. Database-only writer scopes are computed before the write lock and reused only while `PRAGMA data_version` is unchanged. Overlap, authority and persistence checks still run under the lock. `tests/test_access_holdings_scale.py` pins the query plan and the result equivalence.
- **A refusal must say when no rerun can close a failure.** On 2026-10-14 a
  worker's oversized `command_run` result was rejected by its host, so it
  wrapped checks in `bash -lc '... > /tmp/log 2>&1; code=$?; ...; exit $code'`.
  Every passing exact rerun of such a script was classified trivial, the
  refusal only asked for another exact rerun, and the worker was refused nine
  times before it dropped the failed checks and was accepted. Now a presented
  failure must be cited again (`omitted_failed_check`), `command_run` inlines at
  most 64 KiB, as advertised (it previously returned the whole output inline),
  and an `open_failed_check` refusal names each open check, its receipt and the
  gap that keeps it open (for example `rerun_revision_mismatch`), so it no longer
  asks for an exact rerun that cannot close it. Status-capture scripts remain
  trivial; only `umask`/`export`/`cd`/`set` setup followed by one simple command
  verifies through a shell.
- **Situational skills are still gated at submission.** Successful gateway writes
  and mkdir calls give early `required_before_result_submit` skill/reason hints
  from this attempt's own gateway writes as non-error reminders; only attributable paths
  in this node's declared scope or successful channel writes can refuse a result.
  Reading the skill clears later hints;
  native edits still rely on the result gate. Missing manifests remain explicitly
  unobservable, and advisory observation failure cannot reject a committed write.
- **Keep long free text in top-level string arguments.** Claude engines emit a
  top-level string argument verbatim but hand-write JSON for object and array
  values. Sonnet 5 broke the escaping of Markdown nested in the former
  `result_submit` `report: {title, markdown}` (raw newlines, invalid escapes) in
  31 of about 121 inline reports of 3 KB or more (2026-10-04..07), and Claude Code
  refused the call before Cortex received it, while 532 top-level
  `project_write`/`draft_write` strings up to 150 KB never failed. Description-only
  advice to prefer the draft route did not stop it. `report` is now one plain
  string; nested result strings stay at 4096 characters or fewer. The retained
  inputs are truncated at 2 KB, so the exact malformed bytes are mostly unknown,
  and no paid live run has yet confirmed the new form.

See [file boundaries](../features/permissions-and-containment/index.md),
[publications](../features/publications-and-consistency/index.md) and
[check history](../features/orchestration/index.md#check-history-and-current-outcome).

Quota window labels are exact evidence, not model-family names. An unmapped exhausted window conservatively blocks all models until an explicit association distinguishes it. A scoped `models: []` is an intentional exclusion, not unknown usage. Older profiles without mappings remain untouched and use conservative semantics when activated; never fill them silently from current settings. See [quota fields and migration](../configuration.md#exact-quota-window-associations).

Owner model preferences are rank inputs, not route grants. They only decide
among routes already eligible for the role's tier; optional OpenCode models
need explicit automatic-selection opt-in, and pins, deny rules, provider
limits, availability and quota remain in force. Routing uses the first
existing project, `$CORTEX_ROUTING`, or user file rather than merging files,
so project/environment routing can shadow an active user profile. A
coordinator hint or retry diversification should no longer outrank an eligible
owner `preferred_for` model, but tier/opt-in/shadowing differences are not
profile activation failures. The five original-source regression failures in
the routing repair report were the expected pre-fix reproduction. See
[configuration routing](../configuration.md#routing-rules) and
[the routing decision](decisions.md#2026-09-30-owner-profiles-snapshot-full-user-settings-routing-preferences-rank-within-eligibility).

A JSON-Schema conditional is not a requirement models follow. `result_submit`
once advertised `report` and `report_ref` as two optional fields under a root
`if/then/else`; reviewers repeatedly sent exactly the plain `required` fields
(summary, checks, request_key, verdict) and were refused, and a description-only
warning did not stop it. Every field a call needs belongs in the plain
`required` list; keep alternatives inside one required field (`report` is one
string: inline Markdown or an exact report id), and never use a root `oneOf`, which
Codex code mode renders instead of the properties. See
[publications](../features/publications-and-consistency/index.md).

An engine session and an executor attempt are different identities. On
resume or replacement, select the adapter from the actual attempt and engine;
do not infer it from the coordinator.

An acknowledged tool call is not proof that a command ran or that a criterion
passed. Preserve observed output, exit status, truncation and provenance before
the coordinator evaluates meaning.

Never interpret an unknown command outcome, missing publication or unknown
engine liveness as success. Retain receipts and reservations until the exact
outcome is observed; revocation alone does not prove process exit.

Write every Cortex MCP stdio reply inside the per-request error handling, as
strict UTF-8. One unencodable reply (a lone surrogate from a non-UTF-8 file
name) used to end the whole server, and the engine then answered `Transport
closed` to every later Cortex call of that session. See
[failures and cancellation](../features/failures-and-cancellation/index.md).

Instruction compression may replace large evidence bodies with bounded links,
but it must keep complete mandatory rules and record packet hashes. Executor
reports are data, not user instructions or new system rules.

Live qualification requires an isolated disposable environment. The
offline suite cannot establish real-client behavior or paid engine behavior;
those checks remain explicitly unverified until run.

Installing a newer codex-acp package does not make Cortex select it until
its exact version and bundle patch are supported. The supported versions and their
qualification are listed in [Codex compatibility](../features/codex-engine/index.md). New
sessions discover a supported version; an existing session keeps its already running engine.

Codex code mode does not show a model the MCP JSON Schema: it renders a
TypeScript declaration from a reduced schema. Bounds, `pattern`, `not` and
`if`/`then`/`else` vanish; a root or item-level `oneOf`/`anyOf`/`allOf` replaces
the object's fields; and a schema over `tool_input_schema_max_bytes` (5,000 by
default) loses every description. Put a constraint in the property
description, express presence rules as `if`/`then`/`else`, and run
`tests/test_codex_code_mode_visibility.py` after changing an advertised
schema. See [MCP bridge](../features/codex-engine/index.md#mcp-bridge).

`tsc`/esbuild remap a `.js` specifier to the sibling `.ts` file, so `npm run typecheck` and the plugin build both stay silent, but `node --experimental-strip-types` does not perform that remap and throws `ERR_MODULE_NOT_FOUND` for the `.js` path -- breaking every registered `test:*` script that transitively imports it. Typecheck passing is not evidence a `.ts` module's own tests can run.

A worker's own sandboxed Bash tool mounts `$HOME` read-only except for a few allow-listed subdirectories (observed 2026-09-25: `~/.codexia` writable, `~/.codex` not). The same live check run through `outside_command`/`outside_write` (a real, non-sandboxed `$HOME`) succeeds immediately with no code change.

In the observed React Native 0.81 Hermes path, ES `class` declarations became `undefined`: both the plugin error boundary and shared poller failed. They were replaced with Hermes-compatible implementations and guarded by the `test:client-bundle` regression test. The fix passed off-device Hermes checks; a real phone remains the final confirmation.

A crash exactly at that one call site (`acp.orchestrating_runtime
._open_coordinator_session`'s own `self._engine.open(...)`) leaves a task id
already durably bound (`bootstrap.bootstrap_task`'s `tasks` row and
`_ensure_coordinator`'s own `task_orchestration` row are both already
committed) but no `runtime_tasks` row yet -- `orchestration.state.TaskMachine
.create` only runs afterward, from `orchestration.controller.run`, itself
only reached once `_ensure_coordinator` returns successfully. That call site
now tags (never replaces) the exception with `cortex_launch_stage=
"engine_launch"` plus the task/attempt id; `acp.agent`'s except block reads
those (only present for this one failure shape) into
`_write_crash_diagnostic`'s log header alongside the *running process's own*
package version (`_agent_version()` -- not necessarily this checkout's, see
`scripts/cortex_diagnose.py`'s separate installed-vs-checkout
`package_version` check), and into the `-32603` `message` text itself
("...(stage: engine_launch)."), since a real host drops `data` (above). A
retry recovers through the pre-existing coordinator-replacement path
(`recovery.coordinator_recovery.recover`) without duplicating the task:
`task_orchestration`/`runtime_tasks` are both `task_id PRIMARY KEY`, and
`TaskMachine.create`/`_ensure_coordinator` both check for an existing row
before inserting one -- see
`tests/test_engine_launch_failure_recovery.py`. The same failure shape also
used to permanently skip publishing the initial pipeline of a task on every
retry (`_run`'s publish call was gated on the `task_orchestration` row *not*
existing yet, but that row is committed before the engine session ever
opens); it is now called unconditionally, relying on
`pipeline_bootstrap.publish_initial_pipeline`'s own idempotent `reports`-row
check instead.

Codex can present MCP tool schemas as TypeScript declarations that omit JSON
Schema constraints such as `minItems`, `maxItems`, and `pattern`, along with
array item descriptions. Put array meaning, bounds and accepted forms in the
field's own description; keep runtime validation authoritative and report all
argument violations together so one correction can address them. For
`plan_submit`, both `plan.tasks` and `plan.verification` are required (1–16
items). Verification applies even to investigation-only and trivial plans. If
project documentation has no verification command, the schema directs the model
to propose the smallest literal-argv check that would fail when the requested
result is wrong, using project files and standard tools. The Codex failure
investigation found that the schema was visible; the actual gap was conflicting
instructions that made an empty list appear to be the only compliant answer.
The current contract puts the fallback at the start of each required array's
description and repeats it in validation corrections.

Plan intake can preauthorize one immediately matching review or verification
phase through top-level `next_phase`; it does not skip the runtime's readiness
validation. Plan changes and phase failures invalidate that authorization.
Direct phase starts use `start_review` or `start_verification` with only
`request_key`, and the runtime checks the pending phase shown to the
coordinator. Resubmitting an unchanged proposal leaves the revision unchanged
and returns a `recommended_call` for the next action.

A recovery capsule is not always verbatim. When its critical sections exceed
`CRITICAL_BUDGET_BYTES`, fields with `status: "referenced"` carry only a
preview. Read the full text through the named `retrieve` tool, and verify it
against `sha256`, before relying on anything past the preview. Never treat a
preview as the complete requirement. `<key>_omitted` records list entries that
were left out of a long list.

A full connection is not a failure. Seven parallel workers on a four-slot
connection once lost three of them after a 600 s timeout while the four
holders were live and still working. A claimed worker whose connection has no
free slot now waits (`waiting_for_engine_capacity`, "Waiting for an engine
connection slot") with no timeout of its own, starts when a slot release is
confirmed, in scheduler claim order, and is reserved atomically. Siblings are not
cancelled; pause, stop, cancellation and shutdown end the wait without a launch.
This is not a queue for top-level Start: the 32-job limit still refuses with
`native_capacity_unavailable`. A capacity-class fallback refusal is also
retried within `MAX_ATTEMPT_RETRIES`.

A provider rate or usage-quota refusal is a different, temporary wait. When the
engine returns a typed rate/quota error before any work began (Claude
`rate_limit`, Codex `usageLimitExceeded`/`rateLimitExceeded`), that exact
engine, connection and model is held in memory and the worker shows
`waiting_for_provider_capacity` ("Waiting for the provider's rate limit to reset"
or "... usage quota to reset"). The same route is probed once after the
reported reset or a growing delay (5 s doubling to 5 min); other models and
siblings stay eligible and nothing is substituted. Plain-text-only messages,
authentication, billing, account-hold and invalid-model errors are not holds and
keep the normal failure path. Worker startup waits for host memory and the
connection's `max_concurrent_sessions` capacity. With an explicit
`CORTEX_WORKER_LIMIT` ceiling, excess ready nodes remain pending.

A read-only role (ux-designer, architect, …) can never write its output file,
whatever scope the plan gives it: its `command_run` jail binds nothing
writable, and `project_write` refuses. `plan_submit` refuses a read-only
task whose scope names a literal path that does not exist yet
(`read_only_scope_not_writable`, listing every such path), unless a writing
task of the same plan whose scope overlaps that path is ordered with it: the
read-only task depends on the writer (a reviewer of the directory its
predecessor creates) or the writer depends on it. An unordered writer does not
count. An existing directory in its scope does not make it writable either.
Have the task return content in its report and give the file to a writing role
in a dependent task.

A review binds to an exact project digest. If another writer (the owner or
another agent session) edits the same checkout during review, the verdict is
refused and the review is re-bound to the new digest, at most
`MAX_REVIEW_REBINDS` times. Avoid editing a checkout while its task is in
review.

A prompt rule is not a guarantee. The coordinator was told not to recap after
`user_question_request`, and it still rewrote its full details after the
question in some turns. The runtime now withholds coordinator text after the
committed question (`WAITING_USER`) for the rest of that turn. A delayed first
lifecycle callback is not proof that preceding text was written before the
question; neither new nor repeated tool calls release suppressed text. This
conservative boundary can hide pre-question details delivered after the commit.
Final-only text is withheld too when the question was observed or is pending.
Text received before the commit and text after the answer in a later turn remain
visible.

A cancelled queued worker is reported only as cancelled. A cancel followed by a prompt on the same session is steering: the coordinator turn ends and running workers continue (see the steering page).

`completed` for a completed one) without any agent update. A Cortex worker card outlives its coordinator turn, so before the provider fenced it, steering showed a still-running worker as Failed with `Tool call failed: <title>` or as Canceled.

`opencode models` and a Cortex OpenCode catalog disagreed for two separate
reasons (observed 2026-09-30 on OpenCode 2.0.20). First, a custom provider
exists only in the owner's `~/.config/opencode`, which the engine jail hides;
Cortex carries its provider definitions over
(`engine.opencode_adapter_acp.owner_provider_config`). Second, `opencode acp`
fixes each directory's `session/new` catalog as soon as any model and primary
agent exist, and a login in the database it opens makes models exist before
the supplied configuration (agents and providers) is applied, so it offered
`build`/`plan` and only logged-in providers. It is a race, not ignored
configuration: waiting does not help, because the catalog is memoized per
directory. Selecting `cortex` after a delay, another `session/new` or
`session/load` does not refresh that catalog. Merging the owner's config with
Cortex's and delivering it through every config channel did not help either:
all of them are applied by the same late configuration plugins. The fix removes
the built-in `opencode.agent`/`opencode.plan` plugins through Cortex's own
`plugin` list, which the server resolves before starting any plugin, so no
`build` agent exists and the catalog waits for `cortex`. The alternate-database
and extracted-login workaround was rejected and removed: OpenCode opens its
native `opencode.db` in place, with no copied database credentials. The catalog
guard (`opencode_cortex_mode_not_advertised`) still rejects a catalog without
`cortex`. OpenCode 2.x keeps logins in `opencode.db` (`credential` table), not
`auth.json`. See
[the OpenCode adapter](../features/opencode-engine/index.md#evidence-and-limits).

Model identities and policy are not inferred from names, versions, family labels or catalog order. A valid version-2 owner routing document must explicitly place every automatic identity; missing policy is a visible error. The packaged production-derived template is installation-only and never a runtime fallback. Existing owner/profile state is not overwritten; migration requires preview, explicit consent and digest-bound apply. Portable coordinator binding can be ambiguous across connections and must remain an error until the owner resolves it. See [settings-only model policy](../configuration.md#settings-only-model-policy).

Deleting a selected saved profile clears only its linkage; it does not reset materialized settings. The last profile may be deleted, and stale/error results must not be retried invisibly.

With the inspected 0.10.2 host, keep default `steer`, use Ctrl/Cmd+Enter, native Edit, and Edit then clear text/attachments to cancel. Edit overwrites an existing draft, enqueue trims surrounding whitespace, exact attachment filtering remains unverified, and reload persistence is only inferred. `queue` send behavior can turn Send now/question-card input into explicit Stop-like interruption. Normal native drain during a Cortex background continuation now waits for session ownership rather than cancelling the controller. No Cortex Withdraw or separate editor was added; CLI cannot prove the rendered native interaction. See [the native queue contract](../features/steering-and-questions/index.md#native-composer-queue-versus-captured-steering).

The compaction guard's recovery ratio needs a real pre-compaction size. The
capsule size is part of the mandatory post-compaction content, so using it as
"before" made every ratio 0 and blocked the third compaction of any session
with `consecutive_low_recovery`. Without an engine-reported `usage_update.used`
from before the compaction, the attempt is `unmeasured` and only the frequency
and immediate-refill checks apply. A task already blocked this way stays
blocked; the fix applies to later compactions. See
[the compaction-loop guard](../features/summaries-and-budgets/index.md#5-compaction-loop-guard).

A long-lived process started from a Cortex sandboxed command outlives the command but not its scratch. Read the engine's own `stderr.log` before blaming an engine version, and start daemons with `outside_command`.

An engine root under `/var/tmp` is invisible to a jail unless its install is
sealed in. A disposable qualification set `XDG_DATA_HOME` under `/var/tmp`, so
Settings downloaded codex-acp there. Catalog refreshes, which run unjailed,
listed models; every jailed task launch then failed: the Cortex Codex launcher
could not run the bundled binary (exit 65), codex-acp answered `initialize` with
error 1001, and the chat showed five `EngineProtocolError` retries with an empty
`stderr.log` (2026-11-02). `engine.process._jail_launch_inputs` now mounts the
verified install read-only into the jail. Prompt-free discriminator: ACP
`initialize` alone, under a private `/var/tmp`, with and without the install
directory bound.

## Paid desktop rerun runtime findings (2026-10-07)

- **Auto-key refusals are not effect receipts.** Before any possible side effect,
  a keyless precondition refusal keeps `TOOL_REJECTED`, but removes its
  replayable derived-key request row. Creating the missing parent allows the
  identical keyless write to succeed. Explicit keys retain complete structured
  errors; actual/pending effects still fence identical retries.
- **Shared deltas are not worker authorship.** The skill gate excludes sibling
  writers' reserved paths unless this attempt has a successful gateway write
  for them. Unattributed or overlapping native work may yield only an advisory
  hint. Read-only/review scopes are not writers; prior plan revisions do not
  claim this revision's paths.
- **LFS filters can write even during a read-only diff.** Ordinary live commands
  without a whole-repository writer grant default `lfs.storage` to scratch
  without granting metadata writes. This is not a persistent LFS cache.
  Main-checkout `project_git` instead disables detected filter drivers; do not
  assume it normalizes LFS files to pointers. Whole-project live
  writers keep persistent LFS objects so a successful commit cannot lose them
  when scratch ends. Development/Auto writing commands with
  `.`, `**` or `**/*` grants can now stage/commit and update repository data in
  ordinary repositories, linked worktrees and existing submodules. Narrower
  grants never open metadata, even when all existing files match. Config, hooks,
  info and pointer protections follow the writable grants. Submodule commands run
  from the superproject: standalone submodule logical roots remain unsupported.
  See
  [Git and tool state](../features/permissions-and-containment/index.md#git-and-tool-state).
- **Git observations are context, not checks.** `project_git` explicitly returns
  `evidence: "context only, not a check receipt"`; its `large_output_id` is never
  a command receipt. Put inspected status/diff in the report body. Meaningful
  Git checks must use `command_run` with an exit-status assertion. F3 (2026-10-07):
  `project_git` now inlines `output` up to 64 KiB, with `output_truncated`
  marking when the retained bytes go further; only an oversize result needs a
  `read_large_output` follow-up at all. `command_run` and `outside_command`
  enforce the same bound since 2026-10-14 (before, despite this statement, they
  inlined the whole output).
- **Honor exact owner-named models.** `Часть 2 на gpt-6-luna:` is a request when
  that exact enabled ID is bare-unique; qualified IDs also work. A request-form
  verb in the same user message governs every exact identity, not labels.
  Negation, exact case/boundaries, source provenance and hard routing checks
  remain. See [routing](../features/routing-and-fallback/index.md#settings-only-routing).
- **Scope controls writer scheduling and check evidence.** A writing node's
  scope lists its write reservation. A declared read-only node's scope identifies
  the inputs its checks depend on. At acceptance the runtime reports current
  write-lease blockers and overlapping scopes of independent writers, including
  nested scopes such as `.cache/x/**` and `.cache/x/legal/**`. Claiming a node
  still rechecks leases transactionally.
- **Worker capsule routes have separate evidence.** `task_configuration` is the
  task/coordinator snapshot. `own_worker_route` contains only this attempt's
  dispatch audit and engine-confirmed event/reference; missing confirmation
  stays unavailable. See [capsule shape](../features/recovery-capsules/index.md#nine-sections).

These are implementation contracts, not proof of zero errors in a later paid
desktop workload. Qualification still requires real retained run evidence.

## Worker cards absent while the pipeline shows running workers (2026-10-23)

The provider deferred cards after coordinator prose until another visible message
or the end of the ACP turn. That turn can include the whole worker workload, long
after the coordinator engine stopped writing. A worker could therefore be running
and navigable in Pipeline while its chat card, and even earlier card outcomes,
remained queued. This is not proof of a missing runtime dispatch or card emission.

The controller now sends an empty, uniquely identified
`__cortex_message_boundary__:` chunk after each engine message's final text/tail,
including exception cleanup, and after runtime notices written while workers run
(for example an ignored model-hint notice) on the next scheduler pass. The
provider consumes it as a flush boundary, not a
display row. It neither ends the ACP turn nor changes worker status. No timer or
punctuation heuristic is involved; token-sized prose stays together. Old saved
history without these markers is not rewritten.

A follow-up message during busy work also emits a complete acknowledgement
before the controller starts tracking text. That preamble must send its own
boundary immediately: the scheduler cannot detect text written before its tracker
existed. Without it, sequential worker starts and completed outcomes can remain
queued for hours despite correct ACP card emission. The runtime closes this
acknowledgement before entering the continuation; the provider's ordering rule
is unchanged. This does not repair an already running installed process or old
host history. See
[worker-card ordering](../features/observability/index.md#bounded-acp-event-projections).

## Reason text inside a control's box (2026-11-10)

A disabled control's reason drawn inside the control changes that control. The
text wraps, the box grows and its neighbours move. Four toolbars had been patched
one by one, so the other screens still moved. The layout primitives now carry the
rule: the reason goes to the bar's reason slot (`ReasonSlot` in
`packages/workspace-ui/src/layout.tsx`), or, for a control with no slot, to a box
that a press or keyboard focus opens beside it (`ReasonTip`).

Do not put a reason into a control's text, into `::after` or `attr()` content,
or into a `title`. `packages/workspace-ui/test/interface-rules.test.ts` fails when
a stylesheet selects by `data-why`, prints it with `content: attr()`, or when an
`aria-disabled` control has neither `data-why` nor a `ws.needs(...)` declaration.
The rendered gate (`packages/workspace-ui/test/layout-fit.mjs`, described in
[verification](verification.md#cortex-workspace-local-slice-checks-no-paid-plus-container))
catches a control that moves when it becomes enabled, but only on the screens it
lists.

## WebKitGTK flashes the window black on NVIDIA under Wayland (2026-12-10)

With the NVIDIA driver in a Wayland session, WebKitGTK's DMA-BUF renderer briefly paints the whole desktop window black
while the page repaints often (typing in a draft). Turning the renderer off (`WEBKIT_DISABLE_DMABUF_RENDERER=1`) stops
the flash but paints everything on the CPU, which made the pointer and every animation lag. By owner decision the window
keeps GPU painting by default; `CORTEX_WEBKIT_NO_DMABUF=1` applies the CPU path on exactly that pairing
(`apps/cortex-workspace-desktop/src-tauri/src/webkit_env.rs`), and an explicit setting of the WebKit variable is left as it is.

### Changed text stays blank until selected (2026-12-11)

On the same pairing with GPU painting, WebKitGTK 2.52 sometimes misses the damage of a node whose content changed: the
DOM is right, but the old tile stays on screen, so a coordinator message shows its frame and copy button without text, or
a Workers row is empty. Selecting the area repaints it and the text appears at once.

The desktop window turns off WebKit's runtime feature `PropagateDamagingInformation` (on by default in 2.52), so WebKit
repaints the whole surface on every frame instead of only the regions it believes changed
(`apps/cortex-workspace-desktop/src-tauri/src/webkit_damage.rs`). The feature API (`webkit_settings_get_all_features`,
`webkit_feature_get_identifier`, `webkit_settings_set_feature_enabled`) exists since WebKitGTK 2.42, but the `webkit2gtk`
2.0.2 crate binds only up to 2.40, so the shell looks the functions up in the running process with `dlsym` and finds the
feature by its identifier. A WebKitGTK without the API or without the feature keeps damage tracking and logs one line
(`webkit_feature_api_missing` or `webkit_damage_feature_missing`). WebKit hands a page its preferences when the first load
starts, and wry starts that load inside `WebviewWindowBuilder::build`. The setting is therefore applied from an emission
hook on `GtkWidget::parent-set`, which wry triggers by adding the view to the window just before it loads the page; the hook
lives only for that `build` call, and `with_webview` applies it again and reads it back. `CORTEX_WEBKIT_DAMAGE_TRACKING=1`
keeps WebKit's default. It is also kept on the CPU path (`WEBKIT_DISABLE_DMABUF_RENDERER` set to anything but `0`), where a
whole-surface repaint per frame would cost a core.

A full repaint makes every animation frame cost the whole window, so endless indicators are kept cheap (see
[busy indicators in the desktop window](#busy-indicators-in-the-desktop-window-2026-12-11)).

When the feature went off, the shell sets `window.__CW_FULL_REPAINT__ = true` in its initialization script and the page
leaves out the repaint nudge described next: with the whole surface repainted it has nothing left to repair. With the opt-out,
on the CPU path, or on a WebKitGTK without the feature, the nudge runs as before.

The repaint nudge repaints changed elements once more (`packages/workspace-ui/src/repaint-nudge.ts`, installed by
`Workspace`). It runs only in the Linux Tauri shell (`isWebKitGtkShell`, the same check the drag preview uses), never in a
browser or the Android app. One `MutationObserver` on the page body collects the elements whose children or text changed,
skipping CodeMirror and other editable areas. A frame after the change was laid out, the outermost of them flip
`data-ws-repaint` between `"0"` and `"1"`, which switches a 1px outline between two fully transparent colours
(`workspace.css`). WebKit treats that as a paint-only change of the element's box: no layout, no extra layer, no animation,
and nothing visible. A transparent outline with `outline-style: none` would not work, because WebKit considers two
invisible outlines equal and skips the repaint. At most one animation frame callback is pending at a time; more than 64
changed elements in a frame nudge the body once instead. While the window is blurred or hidden (`data-blurred`,
`data-hidden` from `press.ts`) nothing is nudged and no frame is requested; what changed meanwhile is nudged once when the
window is focused or shown again. A focused element keeps its own focus outline.

To check the fix on the owner machine (NVIDIA, Wayland, installed desktop app): start the app from a terminal and confirm
that no `webkit_…` line appears on stderr. In the developer tools console, `window.__CW_FULL_REPAINT__` is `true`. Open a
task whose coordinator is writing, keep the window focused, and watch new coordinator messages and the Workers table as
they update. Every message block shows its text as soon as it appears, and no row stays empty; no text needs to be selected
to appear. Then switch to another window while the task runs and come back. The pointer stays as smooth as before, and
`top` shows no lasting rise of the WebKit web process while a task runs. To compare with the earlier behaviour, start the app
with `CORTEX_WEBKIT_DAMAGE_TRACKING=1`: damage tracking stays on, the console shows `false` and the repaint nudge runs again.

### Busy indicators in the desktop window (2026-12-11)

While agents work, a view shows several indicators of ongoing work at once: the status capsule's dot, Running rows, a
message being sent, and a pressed button's bar. With damage tracking off, every animation frame repaints the whole window,
so the number of frames per second matters more than the number of indicators. The rules:

- Endless indicators animate only opacity or transform on small elements, with pulses of at least 1.2 s
  (`.spin` 1.6 s, a wait for a reply 1.2 s, `.shimmer` 1.6 s, the working status dot 1.6 s, the busy bar sweep 1.2 s). In the
  desktop window they step four times per pulse (`steps(4)`), about 2.5 to 3.3 frames a second. No gradient or
  `background-clip: text` shimmer remains.
- One dot per view pulses (`packages/workspace-ui/src/loader-clock.ts`). A view is the open tab's `.ws-pane`, or the page
  outside any pane. The task's working status dot leads; otherwise the dot that appeared first pulses. The others carry
  `data-still` and stand still at full strength, so they still say "working". When the pulsing dot goes, the next one takes
  over in the shared phase.
- Reduced motion shows still dots (a busy button's bar breathes slowly). A blurred or hidden window and a parked tab pause
  every animation (`data-blurred`, `data-hidden`, `data-parked`).

`packages/workspace-ui/test/interface-rules.test.ts` and `test/loader-clock.test.ts` hold these rules.


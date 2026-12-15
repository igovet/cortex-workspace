# Native runtime

Contracts of the native Rust runtime that `workspace-service` hosts for the
Cortex Workspace: the owner tools' Settings API and automatic setup, access
authority, context rollover, the native document, source, project and command
tools, coordinator questions, routing consent, the brokered command namespace,
the external MCP boundary, conversation order and attachment retention. The
runtime talks to the engines (`claude-agent-acp`, `codex-acp`, OpenCode) over
outgoing ACP; Cortex itself is not an ACP agent and offers no ACP entry for an
editor to launch. Live behavior is qualified through the Workspace procedures in
[verification](verification.md).

## Settings and automatic setup

Build the owner tools for the same compiled channel as the service.
Settings, automatic setup and the service share a host-channel resolver: dev
appends `cortex-workspace-dev` to raw XDG config roots and
`cortex-workspace-dev/state` to raw XDG state roots, and uses `.cortex-dev`
for project configuration. Release retains ordinary XDG roots and `.cortex`.
Runtime channel environment values do not change this compiled identity.
HOME/native-account references and explicit `CORTEX_ROUTING` are unchanged.
`cortex-owner-tools config --host` returns read-free root metadata, so a
displayed binding follows the actual writer; unavailable metadata refuses before
the operation. No existing files are moved.

The channel regression uses the actual setup and Settings entrypoints with
isolated roots and engine following/updating disabled
(`cargo test --locked --offline -p cortex-owner-tools --test channel_settings`).

Each Settings request goes to `cortex-owner-tools config` (stdin/stdout JSON
protocol; `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `CORTEX_ROUTING`,
`CORTEX_WORKSPACE_CHANNEL`, `PATH`, `CORTEX_ACP_RUNTIME_ROOT` and
`CORTEX_OPENCODE_BINARY` are the environment values it reads). Reads use
workspace-service's native `ConfigurationReader` producers; every other
operation uses its native management-API implementation
(`workspace_service::settings_api`):

- `user_defaults` and `routing` updates (user and project files), `mcp_servers`
  operations (`upsert` with `{"keep": true}` env values, `remove`, `set_enabled`),
  `connections` rename, session limit, `validate` and `remove`, and the
  `project_ceiling` read and update in the project store;
- every `routing_profiles` verb (`create`, `save`, `update`, `delete`, `activate`,
  `deactivate`), with the project only selecting which source shadows user routing;
- the default preset (`read`, `apply_default_preset` with per-file diagnostics for
  existing files, confirmed `reset_default_preset` with private backups and rollback);
- `route_catalog` `refresh`, `discover_connections`, `onboard_connection` (an
  existing connection is returned unchanged; otherwise the discovered, qualified
  adapter with a native login is registered and its models observed once),
  `install_engine` (the manifest pin only), `discover_opencode` and `onboard_opencode`.

Each takes the owner lock (`connections.lock`, with the private root and its
`.gitignore`), checks the caller's revision under it, writes atomically with a
fixed order and modes, and refuses with a structured payload (`field`, per-item
`errors` in the request's own key order, `current_revision`). A write that may have
completed reports `machine_outcome_unknown` and is never replayed.

Only shapes the native producers cannot answer refuse, with
`config_api_unavailable` and the reason, before any effect:

- validating a connection whose credential is an OS-keyring reference (no native
  keyring backend is observed);
- `discover_opencode`/`onboard_opencode`/`onboard_connection` for OpenCode when an
  OpenCode binary is installed or named: its version probe must run in the OpenCode
  network-less namespace jail. `discover_connections` (and the discovery an
  `install_engine` reply carries) then reports that engine's status as
  `discovery_unavailable` instead of probing it;
- a catalogue `refresh` whose registered engine has no qualified native catalogue
  producer (only verified Claude and Codex installs, including the exact-hash
  Codex 2.3.0 adapter, are admitted); records that launch nothing report their
  failure outcomes natively;
- `install_engine` when a login marker or the registry cannot be projected, and
  settings or profile values (non-finite or beyond 64-bit numbers, an unqualified
  activation shape) the native engines cannot reproduce exactly;
- `apply_default_preset` when an existing file is malformed in a way the native
  loader cannot describe (invalid JSON or a structural routing error).

An `onboard_connection` whose engine the native catalogue verifier does not admit
keeps the connection and reports `catalog_status: catalog_failed`
(`native_catalog_unavailable` in its first-run status), like the Rust first-run pass.
`cortex-owner-tools setup` runs, with the full launch environment,
the owner tools' own native first-run pass (`startup::first_run` in
`crates/cortex-owner-tools`), waiting
for it; a concurrent pass makes it skip. Its owner root is the owner tools' own, so a
dev-channel build uses its channel subdirectory while `config` uses
`XDG_CONFIG_HOME/cortex`.

`cargo test --locked --offline -p cortex-owner-tools` (`tests/config_parity.rs` and
`tests/config_parity/workflows.rs`) runs every read, the request-shape cases and
write workflows for each operation class above (successful changes, read-back,
stale revisions, every validation family and named loader refusal) through the
tool on identically reset fixture homes, project and project store, and compares
stdout bytes, exit status and the resulting files and modes with the golden
outcomes in `tests/config-parity-golden.json`. Those outcomes were recorded once
from the former Python management API and are now frozen; only wall-clock
timestamps, preset backup stamps and revisions derived from timestamped documents
are normalized. The test needs no Python and also checks that the explicit
refusals above change nothing. Known read differences from the reused producers:
two messages are fixed, value-free native text
(`Saved routing has an invalid shape.` / `Saved routing is not valid UTF-8 JSON.`
for an invalid routing file, and `The current section cannot be represented as a
profile; repair it first.` for a profile section problem). A native storage refusal
(for example an unsafe file) reports the producer's code with this tool's own
message. A relative project is refused rather than read against a working
directory. Integers beyond 64 bits in a settings file are not kept exact on reads;
the writers refuse preserved or requested integers beyond the exact range rather
than rounding them. Ceiling validation lists multiple problems in sorted key
order. An unsafe-storage refusal keeps the native message text. A project-ceiling
write opens a format-11 store without migrating it.

`cortex-owner-tools task-timings` opens the
store only through cortex-core's non-initializing live read-only mode, so a
format-11 store refuses (`legacy_storage_migration_required`) instead of being
migrated. The Workspace service upgrades a format-11 store only on its writable initializing
open, with a verified private backup and validation before commit; the reader does
not upgrade. Continuing Python-era tasks or sessions is intentionally not supported
(a product decision). Native session execution currently selects native-account
routes only; API-key catalogue/efforts visibility is not execution support.

`cortex-owner-tools dev-draft-status PROJECT_ROOT TASK_ID` independently reads
one committed draft by exact ID. It requires the private `WEBDEV_SCRATCH` and
`XDG_STATE_HOME` of an isolated web Dev run and the relocated Dev store bound to
that checkout. It opens Core in live read-only mode and returns only the draft
identity and status. It recognizes both a committed pending owner command and a
materialized draft.


## Access authority and startup

The `access_mode` config option and the standard `session/set_mode` expose the
same Development, Guarded and Auto choices. Only trusted client/owner controls select access; model arguments, display
history and route parameters cannot grant it. Pre-task selections persist in
the existing session-default table and bind atomically with Start. Task changes
are append-only native runtime events, with origin and revision; no storage
format change or user-wide setting rewrite is involved.

Every engine session confirms its observed mode after the model switch. The
mode follows the channel's capability, never the access mode: Claude always runs
in `default`; Codex runs a read-only channel (coordinator, read-only profile or
review-stage session) in `read-only` and a writing worker in `workspace-write`; OpenCode runs
in `cortex`. No session gets `bypassPermissions` or `agent-full-access`. An
unoffered mode refuses startup with `restricted_mode_unavailable`, an unconfirmed
one refuses startup too, and both settle the owned process. Every Claude session
also starts without native shell, edit, subagent, hook, plugin or
owner-configured MCP tools (see
[native engine tools](../../SECURITY.md#native-engine-tools)). Existing sessions are not silently
reconfigured by a later access switch. Permission requests re-read access and
recheck channel/session authority after consent; a concurrent mode change refuses
the pending decision. Auto chooses an offered allow-once option, falling back
to an offered standing allow option. Other native requests follow the access mode's
decision table ([native engine tools](../../SECURITY.md#native-engine-tools)):
a native write to a live store file and any native edit, execute, delete or move on a
read-only channel are refused in every mode, Auto included, Auto allows and records the rest,
and Development and Guarded ask the owner for writes outside the project,
credential and key material, Git control and engine/Cortex configuration writes
and deletions (Guarded also for reads outside the project) with an `Owner
decision: ...` card whose answer is recorded with the owner as decider. Read-only channels
cannot approve a non-read/search native request; Cortex gateway and attached external MCP tools
still pass because their own channel checks apply. See the
[permission contract](../../SECURITY.md#current-workspace-service-boundary-106).

Both `outside_command` and `outside_write` are available to eligible writing
workers in the main checkout in all three modes. Guarded and Development ask
the owner for the specific action; Auto decides eligible requests automatically.
A missing or refused approval blocks the effect. Coordinators and read-only
roles (including reviewers and build-verification workers) do not receive these
routes. Workspace-linked writers can see the tools, but dispatch refuses them.

The broker refuses Cortex private targets and symlink aliases. Inside-project
`outside_write` targets are refused; eligible credential and control-plane
targets are classified, not categorically denied. `outside_command` is an
unsandboxed owner-trust route: checking the cwd does not contain the payload.
Writes use held no-follow parent descriptors,
private temporary files, fsync and atomic replacement. Request identities bind
complete payloads before effects; acknowledged retries return saved results,
conflicting keys refuse, denied requests do not rerun and unfinished effects
remain unknown across restart.

Outside commands supervise their process group and cancel on authority loss. On Linux, a running command also tracks observed descendants by process ID and start time. Owner cancellation and timeout signal those descendants even when they have moved to a different process group.
Their native output is bounded to 64 KiB; excess output reports incomplete and
truncated, never a verified pass. They do not yet provide the retained runtime's
large-output paging or worker passed-check receipt qualification. Ordinary
command_run/project-file tools and the adapter patches remain separate native
domains; no engine process is sandboxed. Engine mode confirmation alone is
not filesystem containment, interception of unrequested native actions, or full
permission-policy parity.

Loading a saved Workspace session replays its history and restores its access
selection, and does not dispatch or recover tasks. A queued owner message can
resume a paused native task: resumption and source admission commit together,
before a fresh coordinator starts. An acknowledged queued-message retry does not
resume again or append duplicate steering. Ordinary prompt controls still
require their separate explicit Resume action. Recovery runs once per newly
opened host. A settled planning checkpoint can start a fresh coordinator
with retained user messages, decisions, plan and current nodes, not a replayed
original prompt. Explicit context limits refuse rather than silently truncate.
Unknown processes, verification/control effects, outside effects and claimed
deliveries stay fenced; loading history is not authorization to replay them.
This does not qualify engine-session cross-process PID reconciliation, attachment
to an already owned daemon. Legacy-task adoption belongs to workspace-service recovery,
not this history-load path. Brokered-command
supervisor attachment is described separately below.

When a technical recovery leaves a question for the coordinator to write,
the service checks the current request and owner epoch before starting a
driver. An existing driver handles the request itself. After an upgrade, a
runtime pause for undelivered work can become a question about the current
plan without starting an engine. This requires the original planning pause,
matching evidence, and settled processes and effects. Owner pauses and
archived work stay untouched. The service counts time waiting for the
answer separately and relaunches the coordinator once the owner replies.

No-paid fake clients cover pre-task and active switches, reload, fresh-session
defaults, one-shot outside-write approval/refusal, paused reconnect with explicit
prompt/queued-message resume, and settled coordinator recovery.
Fake engine/relay tests cover all three engine-kind mode preferences, refusal
of unconfirmed modes, outside-route retries/conflicts, read-only roles, pending
waits, symlinks and inside-project refusal. These are disposable protocol tests,
not installed-client or hostile-code-isolation evidence.

## Context rollover and reconciliation

Native session prompts include current role instructions, the schema-derived
served-tool supplement for Codex, and a fresh retained-state capsule from
`cortex-core::recovery_context`. The general capsule includes the original goal,
retained owner messages and constraints, questions, plan and node results,
source descriptors, access, owner epoch and attempt state. It has per-section
budgets with explicit clipping notices and a 120,000-character snapshot ceiling.
A reviewer gets a separate bounded projection of its active review, including
the current packet edition, read scope, evidence pointers and owner constraints.
The complete current packet is available from `read_capsule` (with
`read_large_output` when deferred); neither prompt delivery nor packet readback
is evidence of file or report coverage. Attachment bytes retain their separate
hash-checked prompt path. The capsule is data, never authority.

Only a completed tool-call signal with `_meta.contextCompaction`, or Claude's
explicit `_meta.claudeCode.toolName=compact`, opens an observed generation.
Start-only and failed signals do not open one. Terminal duplicates share the
same evidence identity; display titles never trigger it. Generation identity
includes the native attempt as well as the wire session, so reused wire names
cannot alias different processes. Five completed compactions in fifteen minutes
stop another burst. Before/after token savings remain explicitly unmeasured;
there is no pre-compaction hook or newly qualified installed-adapter claim.

A continuation rebuilds state and redelivers instructions instead of trusting
engine summaries. If an owner answer or command wake compacts the worker's
context, Cortex settles the original delivery first. A worker that still has
work and no open wait receives a separate continuation with a fresh capsule.
A settled coordinator can be replaced with a new channel and
a recorded replacement generation; an unknown old process cannot be replayed.
Delivery records distinguish built, transmission attempted, exact transport
reply and a later continuation; settling a session supersedes its unfinished
delivery records. Neither a reply nor a subsequent prompt proves model recall.
Owner guidance arriving during capsule/attachment preparation keeps polling that
preparation and wire send before cancelling an active turn; it never poisons a
still-ready engine session by cancelling before its first prompt.

After verification, clean first-pass results may still use the native
retained-summary fast path. Open unverified checks, repair or replan history
instead dispatch a fresh coordinator in Reconciling. It can submit synthesis,
ask single/batch owner questions, or request a necessary replan/scope/escalation.
An answer returns a reconciliation question to Planning; answer_submit can close
that released work only through the same report-integrity, project-digest,
review, latest-verification, pending-input and process-settlement checks.
Uncertified released answers are retained but end Failed, never Completed.
Synthesis is refused in Planning, Waiting User and terminal states.

An authenticated coordinator's synthesis with missing current check names returns
a structured tool error with the current unresolved names and correction guidance,
rather than an opaque authority refusal. A name copied from a previous revision
does not disclose a renamed current check. Duplicate authored disclosure sections
also return correction guidance. Neither error records a synthesis or changes the
completion gates; a corrected proposal is still required. Channel, role and
task-state refusals remain refusals. This feedback is shared by Claude and Codex;
permission approval alone never proves that the synthesis was accepted.

The two final-text routes require every unresolved not_run/unverified check by
name with a concrete blocker, render grouped disclosures once in the selected
language, and refuse duplicate authored disclosure headings. A complete matching
runtime verification command on the current reviewed revision closes a
declared-command gap; unrelated passes do not. Ordinary native worker passed-check
claims require the same attempt's complete successful command receipt and intact
retained output. Ordinary and confirmed outside commands share the assessment
rules described below; failure history is retained, not fabricated evidence.

verification_submit repairs only a failed runtime verification in Planning,
with every current node already completed. It validates literal argv and probes
executable availability before acceptance, preserves the reviewed work and plan
revision, and runs verification again. Shortening away failed commands retains
the existing explicit dropped-check obligation. Exact keyed retries reuse their
receipt; changed payloads refuse.

Replan, scope and escalation share three accepted requests since the last owner
message/answer, surviving new plans. They cancel unfinished work and revoke
worker channels, then settle before new planning. Scope validation rejects
private/traversal paths and owner-denied grants; a scope request itself grants
nothing. Escalation injects the runtime-owned read-only consultant dependency
into the next plan, with recorded report hashes/edition identities and explicit
unavailable references. The model cannot plan that reserved role itself.

Disposable fake engines/relays exercise compaction
redelivery/deduplication, settled coordinator replacement, gap disclosure/refusal,
verification repair, reconciliation questions/answers, all three replan routes
and consultant dispatch. Question-card versions bind their own question/wait
event rather than unrelated engine activity; current channel, epoch and wait
status still fence late answers. Core tests cover budgets, stale channels/epochs,
overflow, disclosure formatting, conflicts and completion failures. These do not
qualify an installed package, live model recall, token savings or a release.

## Native document tools and selectors

Authenticated coordinator and eligible worker channels serve the existing
create_draft, draft_write, write_report, list_reports, read_report, read_draft
and tools_discover schemas. Drafts remain owned by the exact creating principal;
ordinary published reports can be read by other authorized channels in the same
task. A worker may submit its own published report identity instead of inline
Markdown; a sibling's report cannot stand in for its own result.

Publication reuses Core's private, hash-checked immutable documents and crash
journals. The complete mutation payload is bound before file effects; acknowledged
retries reuse their receipt, changed payloads refuse, and an ambiguous draft
replacement never overwrites a newer edit. Catalogue and content reads retain
their native bounded cursors. Source documents are excluded from list_reports
and use the separate native list_sources/read_source domain.
Responses with advertised output schemas are validated before returning.

Discovery returns complete effective schema records or bounded summary pages.
Its cursor binds the principal, attempt, epoch and catalogue revision; it cannot
discover a filtered-out tool. read_batch runs its members through their own handlers
and classifies each native result against the batch inline budget before direct
reply deferral can run. Deferred JSON carries its retained-output ID, byte count
and SHA-256. Deferred images carry metadata and a hint to repeat the individual
call. Command/Git output is retained separately for read_large_output. Oversized authorized schema/catalogue
JSON is retained whole with a deferred large_output_id, not clipped into a
purported complete response.
The document tools advertise no redact_values field: the former runtime's
redaction of newly captured native user messages has no native capture path to
apply to, so the field could never succeed and is not offered.
Source-capture metadata reports not_attempted for these tools; prompt admission,
not a tool read, is the existing native capture boundary.
`read_report` without `report_id` and cursor starts at the newest beginning of
the task's pipeline. The runtime publishes that pipeline itself (below); a task
created before it did, which has not reached a new driver boundary since, still
answers the `pipeline_missing` tool error, which points to `list_reports`.

Each task has one runtime-owned `pipeline.md` in its private home store. The
runtime publishes generated Markdown directly with a journaled, hash-checked
installation and records metadata in the store's `reports` and `editions` rows.
The newest edition appears first with older editions below a `---` separator.
The native driver publishes
it at its boundaries, for every Workspace task: before each
coordinator turn and at each step of the task loop
(`cortex_core::pipeline::sync`, called from `native_runtime.rs`). The first
edition is "Initial pipeline", the report template filled with the owner's
request (first 3,600 characters) and the coordinator route; each later edition
("Runtime <STATE>") is published when the plan revision, state, review cycle or
number of open questions differs from the newest edition, and lists the
original objective, each assignment's status, dependencies and report, open
questions, a review waiver, runtime verification, synthesis and blocker. The
edition is derived from durable state rather than written in the transition's
transaction: a crash after a transition and before its edition is repaired at
the next boundary, and deterministic request keys replay a half-finished
publication instead of duplicating it. A state passed between two boundaries
gets no edition of its own, as in the former runtime. The file is never
trimmed; reads are by bounded cursor. A failed publication never blocks the
task and is recorded as `PIPELINE_PUBLICATION_FAILED` with its code. Tasks
created before this keep no back-filled history: their first edition is the one
their next boundary publishes. `create_draft` does not offer the pipeline
template; the store still refuses it (`runtime_owned_operation`).

Worker results (`native_results.rs`): the runtime chooses the report template
from the profile and stage (`cortex_core::assignment_brief::template_for`) and
publishes an inline report under it. Before the payload binds its request key,
and after an open question's wait refuses, `result_submit` checks that the
required `##` sections of that structure are present; a missing one is the
correctable `report_sections_missing` with `missing`, and after two such
refusals in one attempt the report is accepted with `report_structure`
`REPORT_STRUCTURE_INCOMPLETE` on the result, its `worker_result` event and its
receipt. Only a report template's own guidance comment line is refused
(`draft_guidance_remaining`). A review whose verdict is REQUEST_CHANGES, BLOCK or
INCOMPLETE may cite an open failed check; only APPROVE cannot. A review whose
project changed during review gets `review_project_revision_changed` (or
`review_project_revision_unstable`, or `review_resubmit_required` for a refused
key) as a correctable tool error with a hint to resubmit with a fresh key, after
the re-binding is committed. The assignment brief, its delivery record and the
language rule are described in
[roles and delegation](../features/roles-and-delegation/index.md) and the
[unified system prompt](../features/unified-system-prompt/index.md).

The worker result schema requires `blocker.capability` when `blocker.kind` is
`tool_unavailable`. A verified work-set receipt can be cited as its own check.
A replacement proposal requires whole-checkout evidence, and a work-set
candidate returns its actual and required binding and the indexed field to fix.
Synthesis and answer submissions report missing and unrecognized verification
disclosure names together.

An active review that reaches its tool-call budget can continue after a confirmed
reply if it advanced coverage of required file versions in the same packet.
The next turn can find arguments for the first required unread line in
`resume_project_read` on
outstanding file entries returned by `read_capsule` with `review_coverage=true`.
The assignment prompt includes the first live coverage page. Refresh coverage
after a checkout change by starting again without a coverage cursor. The page
shows stale packet bytes separately from remaining reads and credits exact
matching evidence. The first page also identifies unread and unavailable
required predecessor reports, with the exact continuation cursor for each
linked read in progress. These observations guide the independent
reviewer, who supplies the verdict.

Tool failures are reported by their stable code. Once the channel is
authenticated, a handler failure is an `isError` result whose structured content
holds `code`, the offending `field` when one is known and a short `hint` (for
example `request_key_conflict`, `payload_conflict`, `gateway_write_conflict`,
`invalid_scope`, `replan_limit_requires_user_input`, `pipeline_missing`), so the
model can correct the call. Authority failures stay JSON-RPC `-32001` refusals
whose message is `authority_refused: <code>` and whose `data` holds the same
`code`, `retryable: false` and a hint: a channel that is no longer current, a tool
not offered to the role or stage (`tool_not_offered`), a read-only role, an
owner-protected path (`write_denied`) and a missing owner confirmation
(`deletion_not_confirmed`, `outside_action_not_confirmed`,
`skill_link_replace_not_confirmed`). `result_submit` keeps its own split: its
correctable refusals are tool errors and the rest stay named refusals. Schema-invalid
arguments are `-32602 invalid_arguments` with a pointer to the live schema.
Enforcement is the same in every case; messages never carry another task's data,
a path outside the project or a credential.

Native handlers also serve `task_get_context` (coordinator; the bounded
retained-state context, with a compact receipt for an unchanged repeat read),
`read_capsule` (every channel, its own capsule only; `at_revision` bounds the
captured `sources` section), `check_preflight` (the same program probe plan and
verification admission use; never test evidence), and the writing-worker
operations `project_mkdir`, `project_delete` and `project_skill_link`. Those three
use `project_write`'s authority check (writing role and stage, no open question,
owner deny-write paths, private storage) and `command_run`'s deletion consent:
outside Auto the owner confirms every deletion and every replacement of a
different skill link, and without a confirmation route nothing happens. A durable
started receipt precedes each effect, and a refused confirmation is retained so
an identical retry does not ask again.

The model, effort and language slash commands use the same validation and
configuration serialization as the Workspace selectors.
Unsupported values leave settings unchanged. Status includes the persisted
selection. Other command-shaped slash input refuses before engine dispatch rather
than silently becoming an ordinary work request. Completed sessions still require
a new session: the retained store contract makes a bound task immutable.

No-paid fake-engine/relay tests cover all seven document/discovery tools, retry
conflicts, Unicode pages, principal separation and published-result binding.
Fake-client tests cover selector commands and explicit completed-session refusal.
These checks do not establish complete authoring, permissions or installed-client parity.

Question cards use one card shape: tool call `cortex-question:<question>`,
options `cortex-question-<n>` (a batch: `cortex-batch:<question>:<n>`), the
`__cortex_question` input marker and `_meta.cortexQuestion`. A question without
options offers an instructional action, which is never an answer. Question
cards bind to the prompt's cancellation generation. A card computed
before cancellation cannot open a new wait after pending permissions were cleared;
an in-flight question is interrupted, and a fresh prompt can ask again. Cancellation still waits for the host's observed settlement
rather than certifying a stopped task from the transport notification alone.

## Native source, project and command tools

Authenticated channels serve list_sources/read_source, project_read and
project_git; eligible writing workers additionally receive project_write,
project_edit, command_run and access_request. Source pages retain captured
user text, attachment descriptors and answered questions. Text/base64 is paged;
stored images are returned whole as real MCP image blocks after same-task
size/hash checks. Native answer intake commits the real answering transport
session with the answer. Legacy runtime-authored answer provenance remains readable;
missing provenance is not guessed from a currently open session. Reference-only
file links are freshly observed without changing the original capture or upgrading
a reference into captured content. Main source text has no attachment-size cap.

Project text reads use bounded line pages and retain exact channel-local
coverage. Whole-file replacement requires complete non-truncated coverage of
the current hash; edits accept a partial text read but still require unchanged
whole-file bytes. Missing-path observations allow creation with parents.
No-follow descriptors, regular-file checks, owner denials, atomic replacement
and durable request identities protect ordinary cooperative edits. Successful
writes advance that channel's read evidence; root `.gitignore` writes leave it
incomplete until reread. Overlapping edit matches count as
ambiguous unless replace_all is selected. Mutation acknowledgements retain
byte_count and edits_applied alongside hashes and sizes. Before replacement, an intent binds
old/new hashes and the exact bounded acknowledgement. Restart recovery observes
the no-follow path: new bytes recover that acknowledgement; old bytes return an
unchanged error without retrying the write. Diverged, aliased, unreadable or legacy
unbound intents remain unknown. Reconciliation itself grants no read coverage.
New-file installation uses an atomic no-replace rename, not a temporary hardlink. Text reads have no image-size cap;
images still refuse above 5 MiB (`file_too_large`); PDFs return extracted text; `project_search` and `project_glob` search the project through the gateway. Delivery remains line-bounded. Text processing
still buffers the file, so this is not a bounded-memory large-file guarantee.
Project file tools read and write a hard-linked regular file inside the project: reads use the descriptor, and writes publish a temporary file by rename, which replaces only the directory entry and leaves the shared inode (and any link outside the project) unchanged. `project_write` accepts `encoding: "base64"` (default `utf8`) for exact bytes, with the same path policy, SHA-256 receipts and request-key retention; reads of non-UTF-8 files return identity only. `project_edit` returns `outcome:"unchanged"` when nothing differs, applies without a prior read when each `old_string` still matches uniquely, and on a failed match returns the current page (`current_read`) which counts as a read.

Command/Git output is spooled whole to private channel-owned files, with
64 KiB inline prefixes and byte paging through read_large_output. A clipped
prefix does not mean that retained bytes were lost. Exact retries return the
same observation; key conflicts refuse. Output read authority follows the
coordinator/assignment scope across channel replacement, not arbitrary channels.
The wait instruction and structured response use the same runtime command
reference. A retained command page supplies `tool_call_ref` when one settled
receipt on the reading channel matches the output ID. This includes earlier
unsegmented references. A page with `command_reference_available: false`
does not supply a callable reference, even if its text contains a placeholder.
Legacy-format output bodies retain encoding/status but explicitly lack native
hash certification. Exit, timeout, output integrity and settlement are distinct. Running handles join the existing owner-stop registry;
models receive no stop tool. Brokered command_run launches use an independent
Rust supervisor in the same shipped binary. Its private inherited pipe requires
current authority for preparation mutations and final launch; boot ID, PID, start
ticks, output identity and the exact request are committed before launch is granted.
The supervisor owns the Landlock ruleset, pipe draining, deadline and scratch
cleanup independently of the service. A service restart attaches to the same
private status/output files and restores the owner-stop registry. Stops use a
launch-specific marker consumed by that supervisor, not a recovered PID signal.
The supervisor retains its child leader until group cleanup, then publishes a
fsync'd atomic terminal status after output and sandbox cleanup. Recovery verifies
output hash/size and commits the original receipt/output/finish event together,
without inventing a project-revision digest. Missing, mismatched, dead-without-status
or corrupt handles remain unknown and fenced; legacy, outside-command and runtime
verification handles still use conservative unknown recovery. Such a receipt is then
settled (`complete: false`, `outcome: "unknown"`, never a success) once its process is
provably gone: an earlier boot, a lost supervisor whose recorded payload process group
is empty, or an unsupervised process
and its group gone. A launch whose payload was never released settles as
`command_not_started`. See [recovery and replacement](../features/recovery-and-replacement/index.md).
No branch relaunches a payload. Engine sessions and detached unsandboxed descendants are not adopted.

Service quiesce closes verification admission before the drain completes. The
verifier checks the fence when it advances to the next check, when it records a
command start, and before it spawns a process. An interrupted automatic run
retains observed receipts and records `NATIVE_VERIFICATION_INTERRUPTED`. The
replacement settles the unfinished run as unknown and verifies under a fresh
intent; it does not replay the old command reference.
Read-only Git disables hooks, fsmonitor, external
diff/text conversion and configured clean/smudge/process filters.

Ordinary worker commands use the [Landlock backend](#brokered-command-namespace-backend)
outside Auto, where they run on the host as the owner. Read-only and Guarded are
host profiles with limited writes; Guarded writers can write the live checkout.
Eligible Development writers can write the checkout and use a non-private
canonical host cwd. Private targets,
role checks and owner write denials still apply. Eligible writers can use
`outside_command` directly; recognized privilege requests and supervisor-proven
pre-launch failures also use that route. Auto decides automatically, while
Guarded and Development ask the owner. Started or uncertain runs are not replayed.

Worker results derive evidence strength: verified passed checks require intact
native output, a nontrivial argv, a unique receipt and an unchanged command
project digest matching submission. Confirmed outside commands share that rule.
Wrapper-stripped reads/searches, read-only Git and no-ops are trivial; script
files may verify checks. Trivial, duplicate or unknown passed references become
unverified disclosures with the original claim and a runtime evidence gap.
Verified failures retain their original outcome and evidence strength. A same-name
passing citation closes a failure only for the latest exact argv/cwd rerun,
including across ordinary/outside operations; same-operation profiles still match.
Later failing, unresolved or identity-less runs cannot be hidden by old passes.

An explicit exploratory withdrawal retains failed history with
`retracted_by=probe_withdrawn`. Supported standalone Python syntax/regex/literal
probe mistakes can bind a later passing correction through `invocation_error`;
`command_correction` additionally supports direct Python argparse startup errors.
The runtime derives retraction/supersession links, never passes the old command.
Both outputs, attempt/operation/cwd/profile, unique same-name citation, source
structure and later history must qualify. The pinned RustPython parser normalizes
ASTs entirely in Rust; no Python interpreter is launched. Literal-data proofs use
only the retained pure-builtin allowlist, bounded to 8,192 source characters and
256 AST nodes. Excessive parser nesting is a refused resource limit, never proof
of a syntax error. Static analysis never executes submitted source; unsupported
forms refuse. Real project test/lint/build
and runtime-verification failures cannot use these invocation corrections.
Presented failed citations survive refused submissions and reopening, so retries
cannot omit them. Completion rederives links and checks output integrity again.

General inline-shell status-flow proof and sibling-whitespace attribution remain
separate limitations, not silently accepted.

Native project-file preconditions follow the retained gateway: whole-file writes
check the expected current digest first, then complete same-channel non-truncated
read coverage. Partial read hashes identify content but never authorize overwrite.
Creation accepts the absent-content precondition without requiring a text read.
Missing, incomplete and stale reads have distinct structured correction responses
and rejected write state; they are not access refusals. Re-read and rebuild under
existing authority; keyless precondition failures are not replayed, while explicit
failed keys retain their full rejection and need a fresh key. Exact edits use a
current text read (a partial page suffices), reject ambiguous overlapping matches,
and validate every ordered replacement before changing the file.

No-paid fake-engine/relay scenarios cover source Unicode/image/question reads,
channel-local file preconditions, stale/partial reads, edits and creation,
Git context, access reservations, read-only commands, restricted writes,
full-output paging, retries/conflicts and timeouts. Existing service
tests retain outside-route consent/refusal coverage. Full check-assessment,
legacy read qualification, engine containment and installed-client equivalence
remain unqualified; this is not a full qualification.

## Coordinator questions and skill proposals

The authenticated coordinator serves the existing `user_question_request`
schema, including single questions, batches and `skill_proposal`. Questions
and the Waiting User transition commit before the client sees the card.
Only planning/reconciling can ask; worker channels cannot propose skills.

A separate owner-decision coordinator channel (stage `owner_decision`) is
permitted only while the task is EXECUTING, after a worker's `owner_decision`
blocker. The decision prompt includes the blocker and the assignment-bound
worker brief (including acceptance checks, constraints and predecessor report
references), without further clipping. Older triggers without a retained brief
are labelled as reconstructed from current records. There `user_question_request`
is narrowed to one question with 2–8
options and a recommendation, without batches or skill proposals. The question is
stored as the node-bound `obstacle:<id>` row without a Waiting User transition and
is answered through the existing path. `owner_decision_retry` retries exactly the
blocked node with coordinator provenance: no answered `obstacle:<id>` row is
created, no write denial is lifted and no consent is granted. The cited answer must be a real answered non-permission owner question whose whole question and answer reached that coordinator channel: inline and whole in the transmitted decision prompt, or read to the last byte on the same channel and context generation through `list_sources` (`answered_after`/`next_answered_after`) and direct, non-batched `read_source` pages of `<id>:question` and `<id>:answer` with an unchanged digest. Otherwise the call is refused as `owner_decision_prior_answer_incomplete`. Capsule previews of earlier answers are clipped and marked `complete: false`. See [owner decision blockers](../features/steering-and-questions/index.md#owner-decision-blockers).
Evidence must name 2–5 distinct ordinary published reports in the project store;
the saved proposal includes bounded report titles and case descriptions.
Create/update checks inspect real skill directories without following symlinks.

The native implementation accepts the same eight English/Russian action-matched
approval/decline pairs as the retained runtime. Reversed, mixed and arbitrary
pairs refuse before persistence. Only the validated approval label or `1`
approves; the decline label or `2` declines; other text is unclear.
The decision and return to Planning commit together. Duplicate answers cannot
record another decision. The coordinator receives a claimed continuation, with
the approved `/skill-management` request and coordinator skill instruction,
or an explicit prohibition on creating/updating/linking the declined skill.
The consent instruction also remains available to a fresh planning turn after
reopen. No proposal decision writes project files or bypasses normal planning,
scope, review or verification. Native authoring/tool coverage is still partial;
this handoff is not qualification of a complete skill-authoring workflow.

No-paid fake-client scenarios cover approval, decline, unclear and reversed-pair
refusal; Core tests exercise label pairs, evidence, state and durable decisions.
These are protocol tests, not rendered installed-client evidence.

## Native routing and retained consent

The coordinator channel serves `list_route_options` using the existing empty
input schema. Workers do not receive it. The menu includes configured tiers,
observed permitted efforts, policy sources, role tiers/work kinds, eligible
affinity, unconditional and conditional preferences, stretch ladders, flagship
request names and known/unknown quota bands. `plan_submit` retains
`model_hints` previews with its idempotent receipt; dispatch re-reads current
settings and retained task evidence. Model hints and reasons never grant consent.

Routing uses exact role/alias/wildcard pins, owner preferences and node work kind.
A conditional preference uses an exact node hint as the coordinator's judgement
of owner prose; the runtime does not interpret the condition. Known usage of
95% or more is hot; otherwise usage breaks only the last tie, after purpose,
hint and affinity. Missing usage is unknown, not zero or exhausted. Codex usage
comes from bounded rollout tails; other engines use retained quota observations.
No CLI usage refresh or model call occurs on this native path.

Task-start file fingerprints fence root AGENTS.md/CLAUDE.md requirements.
Changed files produce `changed_during_task`, never new consent. Recorded owner
requests and actual answers precede pins and preferences; imported terminated
chat-history summaries, model reasons, reports and unanswered options do not.
Explicit-route or effort failures refuse without substitution. Ordinary automatic
fallback cannot introduce the flagship tier; explicit escalation or established
consent is required. Native flagship pins without consent also refuse.

The bounded Rust recognizer has static, source-labelled table tests in
`crates/workspace-service/tests/fixtures/routing_consent.json`, exercised by
`native_routes::consent_tests::legacy_consent_case_matrix`. They cover English
and Russian requests/refusals, restrictive selections, passive requirements,
role-purpose binding, selected versus merely mentioned models, opaque identity
punctuation and attached effort. A whole answer may match an option with normalized
whitespace, case and terminal `.`/`!`. For an answer with a comment, the stored
form is the exact option label, a blank line, and nonempty comment text. There
must be exactly one matching option; a mere mention or a partial label does not
count. The full answer remains recorded. Only the option label can grant a route
or specify its scope or effort; the refusal grammar still reads the full answer
and can block or revoke consent. Unselected options and question wording still
grant nothing. Newer direct owner messages and answers
retain their own source identities; imported history cannot preserve an older
user grant or hide an earlier direct refusal of a project requirement.

Plan previews and dispatch share the recognizer. A project requirement carries
`pending_dispatch:project_instruction` with file/line/route provenance and a
note when replacing a hint. Preferred-over-hint previews list `owner_preferred`
and explain that this is not a model mismatch. Eligible hints stay pending
unless their known usage is hot beside a cooler alternative; explicit consent
still precedes usage until hard exhaustion. These deterministic no-paid tests
do not qualify live accounts, installed clients or a complete release.

## Waiting for a worker command

A worker can hand an unfinished supervised foreground command to the runtime.
The wait belongs to the originating task, assignment attempt and channel. The
worker ends its turn and the runtime continues it with the recorded outcome.
See [worker command waits](../features/tool-discovery-and-read-batch/index.md).

## Brokered command namespace backend

<a id="brokered-command-landlock-backend"></a>

Ordinary worker commands in Guarded and Development, read-only roles and runtime
verification use `native_command_live.rs` with the Landlock rules of
`native_sandbox.rs`: the payload is the real program at its real working
directory with the owner's tools, PATH, HOME and shared network, and it enters
the prepared ruleset between fork and exec. No namespace, mount, overlay, snapshot
or bubblewrap is used. The supervisor probes the exact ruleset with `/bin/true`
before admitting a payload and refuses unavailable setup
(`landlock_unavailable`, `landlock_probe_failed`); there is no unsandboxed
fallback except the consent-backed host route. Managed Codex and linked-worktree
commands use the read-only profile at the real checkout with their cwd confined to it.

Read-only commands write only a private scratch (TMPDIR, a fresh directory below the
project's own `.tmp`, see `cortex_core::project_tmp`), explicit write grants
(verification's ignored directories) and package/build caches; Guarded writers
also write their checkout and the owner's non-sensitive HOME tool directories;
Development writes the same places. No profile writes the system `/tmp` or `/var/tmp`:
`TMPDIR`, `TMP`, `TEMP` and the tool-specific temp variables name the scratch. Read-only roles and Guarded cannot read
the owner's keys and credential stores or the project's secret files; every
profile hides the live Cortex stores outside a writer's checkout. Control paths
and owner write denials stay read-only. A writer's checkout is an open write tree
(see [the Landlock command boundary](../../SECURITY.md#landlock-command-boundary)):
the live store files there are sealed by the argv check instead.

Main-checkout `project_git` instead runs fixed read-only status, diff and history observations with
global/system configuration, optional locks, hooks and fsmonitor disabled.
Diff disables external diff and textconv. The broker probes for repository
filter keys and disables discovered drivers. See the [Git path and command boundary](../features/permissions-and-containment/index.md#git-and-tool-state).

Runtime verification and program preflight use the read-only profile with the
shared network, the owner's tool path and writable grants for eligible existing
ignored checkout directories and allowed caches. Output capture and cancellation
remain separate from containment. See
[namespace checks](verification.md#native-command-namespace-checks).

## External MCP boundary

Only owner-registered stdio servers are attached; a project or model argument
cannot add one or override a registry command, environment or grants. Entries no
engine is ever handed are ignored: an entry without a stdio `command`, an entry
named `cortex`, `coordinator` or `worker`, and a repeated name. Their URLs,
headers and environment are neither stored nor forwarded. An unconfigured
stdio entry refuses before session admission with
`external_mcp_server_unconfigured`. An empty list still attaches eligible
configured servers.
No registry inside the project tree is read. The owner's private per-project registry
(`cortex/projects/<digest of the logical root>/mcp-servers.json` in the owner's Cortex
configuration) is merged over the owner-global one: its `servers` replace or add by
name and its `overrides` switch machine servers on or off for that project; a
malformed file refuses. Configuration is snapshotted when a native
project host opens; a new host is needed to apply changed grants.

The native host uses mandatory Linux Landlock: the real filesystem stays readable
except the owner's keys and credential stores, the project's secret files and the
Cortex stores; writes go only to administrator write grants, the private runtime
directory and, for writing workers, existing non-root scoped paths. A scope path that
does not exist yet (a file the worker is about to create, or a pattern) is not
granted to the server: it is neither created nor widened to its parent.
Administrator grants must exist, contain no protected paths/symlink ancestry,
must not be, contain or sit inside Cortex private state (the owner's Cortex
configuration and data directories, or a directory directly holding `.cortex`,
`.cortex-dev`, `.git`, `.ssh` and similar), and cannot overlap the project. The
check is bounded (the grant, its direct children and well-known locations), not a
recursive walk: a grant tree may contain symlinks and ordinary files (a Node
install under NVM, a server's own `auth` directory); the Landlock policy
enforces what a symlink may reach. Missing administrator grant
paths are withheld. Invalid grants or scopes, unavailable containment, a failed
launch or relay, or a server process that exits before `session/new` fail closed
for that server only: the session starts without it and the runtime records
`NATIVE_EXTERNAL_MCP_WITHHELD` (`channel_id`, `server`, `reason`) plus a failed
timeline note naming the server and reason. Reason codes are
`executable_unavailable`, `runtime_directory_unavailable`,
`runtime_endpoint_path_too_long` (no eligible runtime directory leaves the
built-in codebase server's Unix socket path within the platform limit; checked
before launch and distinct from `runtime_directory_unavailable`),
`grant_path_refused`, `worker_scope_refused`, `protected_path_refused`,
`containment_unavailable`, `launch_failed`, `relay_unavailable`,
`code_index_unavailable`, `code_index_timeout` (the runtime-owned checkout
index the built-in codebase server prepares for a cold read-only channel failed
or exceeded its 30-second bound) and `server_exited_before_session`. The exit
check is a single observation just before `session/new`; a server that dies later
is reported by the engine itself, not by this event. There is no uncontained
fallback: a contained server is never relaunched without containment. The
session start still fails if a launched server's exit cannot be
confirmed during cleanup.
Each contained child has private writable scratch/runtime storage. The network is
shared; the `network` flag is accepted but not enforced.
This is not hostile-code isolation or full external-server compatibility qualification.

An owner can instead choose, explicitly, to run a server uncontained:
`"containment": "none"` on its registry entry, or as the root registry default
(`"containment": "none"` beside `servers`), which an entry's own
`"containment": "contained"` overrides. Absent everywhere, a server is contained;
any other value makes the registry invalid (`invalid_mcp_registry`). An
uncontained server gets no Landlock policy and no
`no_new_privs`, so it runs with the owner's full user authority. Its
administrator path grants, `network`, `runtime_dir_env` and worker scopes are not
evaluated, the missing-grant-path filter does not apply, and the per-file
project walk that builds the Landlock policy is skipped entirely (on a checkout
of this repository that walk took about 9.5 s per contained server start). It
still launches only the resolved registry executable, with the registry
environment plus the owner's `HOME`, a built `PATH` (the executable's own
directory, `~/.local/bin`, `~/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`),
`LANG=C.UTF-8` and the host process's `XDG_RUNTIME_DIR`; it gets no private
`TMPDIR` or runtime-directory variables and never a channel credential. It is
still reached only through the channel-bound relay, keeps tool-grant narrowing,
reservations and no-replay, and still runs in its own process group, killed at
session end. A process that leaves that group (for example a daemon that calls
`setsid()`) is outside this kill guarantee. A genuine launch failure is still
withheld per server with the reasons above.

Core reserves every tool call transactionally before dispatch, binding the channel,
server, typed request ID and parameter digest. Complete replies are retained before
return; identical calls replay the retained reply, conflicting calls refuse, and
pending/unknown effects never dispatch again. Channel revocation stops the proxy.
The configured environment stays in memory; private call receipts can contain tool
results, but public history does not expose those bodies.

## Workspace conversation order

For a bound Workspace execution, `history.page` and `history.earlier` return the
session's display rows with their existing decimal-string `sequence` and stable
`historyId`. Decision cards from `decisions.list` and `decisions.get` have
`conversationSequence` on that same scale. A card belongs **after** the row at
an equal position and **before** the next greater position. Position `0` means
before the first row. Compare positions numerically without losing integer
precision; break ties between rows by `historyId` and between cards by
`conversationTieBreaker` in ascending ordinal string order. Use the existing
identities for rendering and deduplication. For grouped history, use its first
visible source row for placement.

The transaction that records a native question or permission opening captures
the last retained display position. Consecutive openings at one position are
ordered by their opening events, and members of one question batch by form order.
Answers and withdrawals update their cards without giving them new positions.
Older decisions without an opening anchor are placed using the display rows'
retained timestamps as best-effort evidence; no exact historical interleaving
can be reconstructed when those timestamps are ambiguous or missing.

Each history page, including a tail or an earlier page, carries
`decisionRevision` for the cards observed in its own read transaction. A
`decisions.list` page carries the revision of its **complete** decision set,
even for an empty page. Within one project and execution, publish a history
and decision update together only when the revision on the history page matches
the revision on every decision page used. The token is opaque: it changes when
a card's display or actionable answer preconditions change, not just when
text streams into history. If a decision cursor becomes stale, restart the
decision read; do not merge partial sets. The token does not bind history rows
to one common page boundary: use the existing history cursors and row identities
to page or extend the loaded range. All new fields are additive in Workspace wire 1.12. An older peer or a
history without a verified execution binding may omit the revision; absence
does not establish agreement.

## Attachment retention

Bodies are stored in private task source-block files, not SQLite or base64 prose.
The existing source/revision/report tables retain hashes, user_direct trust labels
and capture-time availability/reasons. Local resources require fd-verified
containment, regular-file/owner/single-hardlink checks. Remote links remain references,
never network fetches. Per-block and total attachment caps are both 10 MiB, and
a task's retained attachments across all source revisions stay within 10 MiB.
Rejected images never create a task or a source revision. Outgoing engine prompts verify retained hashes
before sending actual ACP content blocks.

### Engine-facing attachment blocks

The blocks follow the engine's `agentCapabilities.promptCapabilities` (observed at
`initialize`; an absent field means no image and no embedded context) and what
the bundled adapters read:

| Attachment | Sent as |
| --- | --- |
| Text (`text/*`, JSON, XML, YAML and similar, `+json`/`+xml`, or valid UTF-8 without a MIME type) | `{"type":"resource","resource":{"uri","mimeType","text"}}` when `embeddedContext` is advertised; otherwise a text block with a header (name, MIME type, size, sha256) |
| PNG, JPEG, GIF, WebP | an image block when `image` is advertised; otherwise a marker |
| SVG, BMP and other image types | a marker. At capture they are not retained at all (`unsupported_image_type`) and the prompt text says so |
| PDF | a blob resource for claude-agent-acp 0.107.0, which decodes it; for codex-acp 2.6.0, which would put base64 text into the model context, a marker that the PDF is attached but not readable. No text is extracted |
| Any other binary | a marker with name, MIME type, size and sha256, never base64 |

Each attachment is sent once per engine session. Later prompts of that session
list the already-provided attachments by one marker instead of re-sending them;
a replacement session starts again with the full set. The 10 MiB per-task cap is
unchanged.

Ingress notes: a resource link without retained bytes (remote, missing, private or
unreadable) is named in the coordinator prompt text with its URI and availability, and
the recovery snapshot's source list carries each block's name, URI and MIME type.
`resource_link` URIs under `.git`, `.cortex` or `.cortex-dev` are never read or retained,
as for re-resolution. An answer typed while a turn runs (`steer_busy`) keeps its
attached images and resources: they are retained as the task's next source revision
(`USER_ANSWER_ATTACHMENTS`, no steering and no interruption) and reach the engine in the
prompt that delivers the answer; the answer itself is the typed text only. A Workspace
answer (`decisions.answer`) retains its files in the answer's own transaction; the
`USER_ANSWER_ATTACHMENTS` event names, file by file, the question whose answer carried
it, and `decisions.list` reports each answered question's own files as
`answerAttachments` (`{name, mimeType, size, sha256}`). An older event without those
names is shown only for a lone, non-batch question answered in the same transaction.
An option answer's `text` is the option's label, optionally followed by a blank line
and the owner's own words, and is recorded exactly so; the runtime's stop question and
a skill proposal (`optionsOnly`) refuse added words (`option_comment_unavailable`), and
a permission takes its option alone. A failed admission can leave private,
unreferenced files; these are not successful input or permission evidence.
Engine-side native NDJSON
frames keep a 16 MiB budget. Inbound buffering is four frames.

## No-paid checks

Run sequentially from the repository root:

```sh
cargo fmt --check -p workspace-service -p cortex-core -p cortex-engine
cargo test --locked --offline -p workspace-service -p workspace-protocol -p cortex-core -p cortex-engine
cargo build --locked --offline -p cortex-owner-tools -p workspace-service
```

The Rust integration executables are their own fake engine and relay peers; all
projects and stores are disposable. Where the shell itself has unprivileged
namespaces (a host-direct run, not a nested sandbox),
`CORTEX_REQUIRE_NAMESPACE_FIXTURES=1` makes the namespace journeys run instead of
skipping them; the same variable works with the disposable-container Cargo runner in
[verification](verification.md#native-command-namespace-checks). These are
disposable protocol tests, not installed-client or hostile-code-isolation
evidence. Paid checks require a separate explicit owner request for the named
mode. See [verification](verification.md) and [architecture](architecture.md).

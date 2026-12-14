# Permissions and execution containment

> Status: migrated from the former ACP reference. Statements were not re-verified line by line against source in this pass; claims without a source path are unverified until reviewed. The former Python runtime was removed on 2026-11-16: references to its modules and tests were dropped, and statements that cited them describe behavior carried from that implementation that has not been re-verified against the Rust runtime.

The runtime owns action authority. Engine processes are not sandboxed; the engine
session mode, its disabled native tools and the runtime's answer to each native
permission request bound native tools (see [Native engines](#native-engines)); drafts,
commands claimed as checks and external MCP calls go through a channel-bound gateway.
A plan proposes scopes; it cannot grant privileges, choose a model or create a
session. Coordinator and consultant are read-only. Reviewers cannot edit source.
Database-architect and performance-engineer are read-only specialists too.

Permission card command subjects JSON-quote empty arguments and arguments
containing whitespace or control characters, including newlines and tabs.
A subject longer than 600 characters has an explicit omitted-character count
in the card title; `rawInput.subject` retains the complete subject. This is a
display safeguard, not a change to the command or authorization rules.

Standalone extracted Dev qualification exercises the native read-only verifier
inside the candidate service process before desktop input. It fails on an
incomplete receipt rather than substituting a successful bare-host check. See
[extracted Dev readiness gates](../../cortex-workspace/testing-and-acceptance.md#extracted-dev-readiness-gates).

## Built-in codebase endpoint

`crates/workspace-service/src/native_mcp.rs` selects a private runtime directory for the bundled codebase-memory server using the canonical checkout and the complete socket path budget for the effective UID. Cortex prefers the owner's `XDG_RUNTIME_DIR` when it is canonical, owner-owned, mode 0700, short enough, and has trusted ancestors. This avoids checkout ancestors whose permissions the daemon refuses. When the per-user runtime directory is unsuitable, Cortex tries the private project scratch path within the same socket budget. Both paths exclude system temporary directories. If neither candidate fits, Cortex withholds this server before launch with `runtime_endpoint_path_too_long`; failure to prepare the private directory is `runtime_directory_unavailable`. These categories do not establish the cause of an earlier server exit. A shorter eligible project or runtime path can avoid the length limit without weakening the ownership checks.

When the bundled indexer reports a pre-publication abort, the proxy checks its
catalogue on the same authorized connection. It distinguishes a missing
index from an existing listed index with graph nodes. An incomplete or
unavailable catalogue leaves availability unknown. The reply retains the
confirmed stage and a bounded diagnostic. Projects can use direct reads if
index coverage is unavailable. The bundled attachment uses private Git discovery
excludes for protected project inputs without changing owner Git configuration or
the checkout. Repository overrides or tracked denied inputs can still cause a
fail-closed abort: Landlock remains in force. A complete matching private journal
record may identify `semantic_manifest_failed`; otherwise the cause remains
unspecified. Diagnostics do not include the protected path or raw journal.

## Workspace draft proposals

[Agent proposals for saved tasks](../../cortex-workspace/local-task-execution.md#agent-proposals-for-saved-tasks)
that start no work are decided by the runtime without an owner question: a
new draft outside a sprint, an edit of a never-started draft (attachment
replacements included) and a title rename of a kept started task. Each is
recorded as `TASK_PROPOSAL_APPLIED_BY_RUNTIME` (decider `runtime`, rule
`no_work_started`) with a line in the task conversation. Adding a new draft to
a sprint, whose queue may start it, needs a separate **Allow once** owner
decision for that exact proposal; Auto mode does not approve it. In both cases
the Workspace service checks the executing channel, attempt, owner epoch, the
current registered project and the draft or sprint version again in the
transaction that applies the proposal. A repeated request key cannot reapply a
mutation.

## Discovery and bounded read batches

[The additive read API](../tool-discovery-and-read-batch/index.md) requires a
live task and, for workers, a running resolved assignment. It intersects the
current offered catalogue with an explicit evidence-read allowlist; descriptive
read-only annotations grant nothing. Every inner read retains native task/owner
binding and schema validation. Authority loss or role/stage catalogue change
aborts delivery, not just the next read. Existing individual historical evidence
reads keep their existing behavior. No evaluator or new containment claim follows.

## Native engines

No engine process runs in an OS jail: Claude Code, codex-acp and Codex App Server
run as the owner with the launch environment's `HOME` and the connection's native
directory, can read what the owner can read, and share the host network. This is an
owner decision (2026-11-25: the engine must read and see everything the owner
can), not a deferred gap; no read or network isolation is added. What
bounds a model's native tools is the engine session's mode and tool
configuration, set in `crates/workspace-service/src/native_engine_policy.rs`, and
the runtime's answer to each permission request the engine sends
(`classify` in `crates/cortex-engine/src/permission.rs`). Project changes and
commands are meant to go through the scoped Cortex tools (`command_run`,
`project_write`, `project_edit`, `project_delete`, `outside_write`,
`outside_command`), which check role, assignment, deny-write paths, deletion
consent and protected targets and record receipts. See
[SECURITY.md](../../../SECURITY.md#native-engine-tools).

**Engine session mode.** The mode depends on the channel's capability, never on
the access mode, and no session gets `bypassPermissions` or `agent-full-access`:

| Channel | Claude (claude-agent-acp) | Codex (codex-acp) | OpenCode |
| --- | --- | --- | --- |
| Coordinator, consultant, read-only profile, any review-stage session | `default` | `read-only` | `cortex` |
| Writing worker (any access mode) | `default` | `permission-profile:cortex-workspace` (else `workspace-write`) | `cortex` |

A read-only session whose adapter offers no such mode does not start; the
`NATIVE_SESSION_START_FAILED` event records `restricted_mode_unavailable`. The
refusal is deterministic for that adapter build, so it also records a 15-minute
`ROUTE_UNAVAILABLE` hold for that connection (reason `restricted_mode_unavailable`,
the role that needed the mode). Automatic routing then moves to a compatible
connection at once, or pauses with a precise route reason, instead of relaunching
the same incompatible connection; once the hold lapses the next start probes the
adapter's modes again. Transient transport failures keep their ordinary retry. The
chosen mode is recorded as `NATIVE_ACCESS_MODE_CONFIRMED`.

**Claude.** Every Claude session Cortex starts (coordinator, workers, reviewers,
sprint planning and short model texts) passes `session/new`
`_meta.claudeCode.options`: `disallowedTools` removes native `Bash`,
`BashOutput`, `KillShell`, `PowerShell`, `Edit`, `MultiEdit`, `Write`,
`NotebookEdit`, `Skill`, the subagent, scheduling, worktree, plan-mode,
task-stop and outward notification tools from the model's context;
`allowDangerouslySkipPermissions: false` makes bypass unavailable;
`strictMcpConfig: true` keeps only the MCP servers Cortex attaches (the `cortex`
relay and the owner-registered external servers attached to that channel);
`plugins` and `skills` are empty; hooks and auto-memory are off. A managed task
session also loses native `Read` (it reads through the gateway's `project_read`);
side-chat and assistant sessions have no gateway and keep it. It also loses
native `Grep` and `Glob` (it searches through the gateway's `project_search` and
`project_glob`; auxiliary sessions keep them). `WebFetch` and `WebSearch`
remain (the catalogue has no fetch tool). Claude Code reads and searches
inside the project without asking. Cortex supplies four project-root `ask` rules:
`Read(./.cortex/**)`, `Read(./.cortex-dev/**)`,
`Read(./.cortex-dev-owner.json)` and `Read(./.cortex-workspace-dev.json)`, so a
native read there becomes a request the runtime decides by the table below.
These are `Read` rules, not separate `Grep` or `Glob` rules or a guarantee about
all search behavior. Requests that the engine does send are evaluated by Cortex.
Claude has no native write tool; its writes are the gateway's `project_write` and
`project_edit`, whose protected paths follow the same on-request rule (see below).

**Codex.** The native Codex launcher forces `shell_tool` and `view_image` off,
with subagents, plugins, hooks and apps, verified with `codex features list`
before App Server starts, and codex-acp's thread config carries the same
switches, so Codex runs commands and reads images only through Cortex tools.
Native `apply_patch` is removed at launch: Codex has no feature flag or `tools` key for it, but a per-model
`apply_patch_tool_type` of null in a model catalogue removes the nested `apply_patch` declaration, and the
native Codex launcher passes `-c model_catalog_json=<file>` for it. The file is the bundled Codex's own
current catalogue (`codex debug models`, which includes the signed-in account's models) with only
`apply_patch_tool_type` set to null on every model, written privately (mode 0600) under the runtime's
temporary directory and named by the SHA-256 of its content, so every model id is preserved. Codex then
writes only through Cortex (`project_write`, `project_edit`), like Claude and OpenCode. If the catalogue
cannot be read, parsed or written, the launcher records a diagnostic line on its stderr and starts Codex
unchanged, never blocking it; then the path-classified `apply_patch` described below remains. Models added
to the account after a session starts appear in the next session. (Observed offline with bundled Codex
0.154.0 against a local request-capturing endpoint: the `apply_patch` tool is present without the file and
absent with it, and `codex debug models` lists the same ids.) Codex has no native read tool. In the fallback,
in `read-only` every `apply_patch` asks and is refused. A
writing worker runs in the Cortex worker permission profile
(`permission-profile:cortex-workspace`), which the native Codex launcher defines
for every session as non-persistent `-c` layers: Codex's built-in `:workspace`
profile (what `workspace-write` maps to) with `.cortex`, `.cortex-dev`, the dev
owner files and fixed credential names at the project root (`.env`, `.env.local`,
`.env.development`, `.env.production`, `.env.test`, `.netrc`, `.npmrc`, `.pypirc`,
`.htpasswd`, `.git-credentials`, `.kube`, `credentials`, `credentials.json`) kept
read-only, plus `approval_policy="on-request"` and `approvals_reviewer="user"`;
`:workspace` itself keeps `.git`, `.codex` and `.agents` read-only. `apply_patch`
edits other project paths without asking; a patch into a read-only path or outside
the project fails Codex's writable-path check and becomes an approval request the
runtime answers by the table below, and only an allowed patch is written (observed
with Codex 0.166.0 and codex-acp 2.6.0 against a local mock model endpoint, no
paid call; see [SECURITY.md](../../../SECURITY.md#native-engine-tools)). An
allowed patch into a new directory below `.cortex` fails, because Codex creates no
missing parent after approval; `project_write` creates parents. Codex 0.166 accepts
only exact paths as read-only entries (a glob only as `deny`, which would also hide
the file), so a credential name elsewhere in the project is still written without
asking. An engine without the profile (a custom launch command) falls back to
`workspace-write`, where an in-project patch into `.cortex` or a credential file
gets no runtime decision. Codex's `unified_exec` feature stays listed as enabled: no supported
switch of Codex CLI 0.166.0 changes it. With the launcher's flags the local CLI's
model-visible inventory declares neither `exec_command` nor `write_stdin`; that
does not cover a custom launch command or a live session. See [Codex shell tool
inventory and `unified_exec`](../codex-engine/index.md#codex-shell-tool-inventory-and-unified_exec).

**Codex MCP approvals.** Codex 0.166.0 asks for approval of every MCP tool call
whose tool is not annotated read-only (or non-destructive and closed-world). The
native Codex launcher therefore defines each relay it hands to App Server (the
`cortex` gateway and every attached external server) with
`default_tools_approval_mode="approve"` in the same inline `mcp_servers.<name>`
layer, so these calls raise no engine approval; the gateway and relays still check
the channel and exact operation inside every call. (Checked with the bundled Codex
against a local mock model: an unannotated tool ran with this mode and failed with
"MCP tool call requires approval" without it; an unknown value refuses the config.)
If an approval still arrives, codex-acp 2.6.0 sends a correlated one (call id of a
started MCP item, which Workspace binds to the `cortex` tool) or, when it cannot
pick one started item (several Cortex calls of one Code Mode script in flight), a
standalone one titled `MCP tool call approval` with call id
`elicitation:<session>:<server>:<n>` and only the server name and Codex's message.
Workspace allows a standalone approval once (`channel_mcp`) only for the session's
own `cortex` server, in every role; another server's standalone approval follows
the table below. A card that still reaches the owner names the MCP tool and
server, plus the call's arguments (bounded and redacted) when the engine
reported the started call, instead of "no command text and no path".

**Runtime answers.** Cortex gateway and attached external MCP tools pass for
every channel, because the gateway or relay re-checks the channel and operation.
Native subagent and question tools, and every non-Cortex tool of the consultant,
are refused. Cortex uses the same table for native requests from Claude, Codex
and OpenCode (`classify` in `crates/cortex-engine/src/permission.rs`, path classes
in `native_engine_policy.rs`):

| Target | Guarded | Development | Auto |
| --- | --- | --- | --- |
| Read or search inside the project | allow | allow | allow |
| Read or search outside the project | ask the owner | allow, recorded | allow, recorded |
| Write or edit inside the project (writing workers) | allow | allow | allow |
| Write or edit outside the project (writing workers) | ask the owner | ask the owner | allow, recorded |
| Deletion | ask the owner | ask the owner | allow, recorded (`auto_deletion`) |
| Credential and key material anywhere, read or write | ask the owner | ask the owner | allow, recorded (`auto_credential`) |
| Git control files, engine and Cortex configuration, write | ask the owner | ask the owner | allow, recorded (`auto_control`) |
| Cortex private state (`.cortex`, `.cortex-dev`, dev owner files, service state), read or write | ask the owner | ask the owner | allow, recorded (`auto_private`) |
| Live store files (`cortex.sqlite3` and its `-wal`, `-shm`, `-journal`, the store's `.*.lock` files), write | refused (`cortex_live_store`) | refused (`cortex_live_store`) | refused (`cortex_live_store`) |
| Web fetch and web search (engine tools) | allow, recorded | allow, recorded | allow, recorded |

Read-only roles and review-stage sessions get only the read rows and the web-fetch row. Their ordinary native edit, execute, delete and move requests are refused in every mode, Auto included, under the `read_only` rule. The structured `outside_command` tool is the explicit host-operation route. In Guarded and Development the owner approves the exact argv and working directory before launch. The child process has the current user’s read and write permissions. `outside_write` still requires a writing worker and an allowed scope. A native write to a live store file on such a channel is refused under `cortex_live_store`, which is checked first. A web fetch, which only reads, is not refused there and follows the web-fetch row like any other channel's. This table applies to native engine tools and to the Cortex gateway's reads outside the project alike: a gateway `project_read` of an absolute host path is classified by the same rules as a native read (`admit_host_read` in `crates/workspace-service/src/native_access.rs`): inside the project it needs no decision; outside the project, and a credential or Cortex private path, Guarded asks the owner with a card naming the path, Development allows an ordinary outside read, and Auto allows, each recorded as `NATIVE_PROTECTED_PATH_DECIDED` with the rule (`outside_read`, `auto_outside_read`, `credential`, `cortex_private`) and decider; a batched read never waits for an owner and is refused unless the table allows it, and read-only roles follow the read rows. The gateway has no web fetch or search tool, so those requests exist only as the engines' native `WebFetch`, `WebSearch`, `webfetch` and `websearch`, decided by the web-fetch row. Cortex private state is allowed on request by owner decision (2026-11-25): a task that needs something changed there gets it once the owner allows it, never silently and never refused outright. Native writes to the live store files are refused in every access mode, Auto included (`cortex_live_store`); Auto allows only the remaining native requests without an owner card. The runtime holds POSIX locks on them and commits through the database and its WAL, so a write from another process can corrupt the running store. The gateway (project file tools and `outside_write`/`outside_command`) is decided separately and does not share that Auto refusal: a direct `project_read`, `project_write` or `project_edit` of Cortex private state and a gateway write of `.git` or of a credential file (`.env*`, keys and credential files by name in any directory, not source that only mentions a token or password) are allowed on request (`NATIVE_PROTECTED_PATH_DECIDED`; refused `protected_path_not_confirmed` when no owner can answer). A gateway write of a live store file (`cortex_live_store`) is refused in Guarded and Development, but in Auto the runtime admits it (`admit_protected` and the outside-effect decision in `crates/workspace-service/src/native_access.rs`). Safety implication: in Auto a gateway write can reach the running database or WAL and corrupt the store; it is not protected by the native refusal above. Inside `read_batch`, `project_mkdir`, `project_delete` and the skill-link tool these paths stay refused (deleting a credential file follows the ordinary deletion rules). A plan scope, `scope_request` or `access_request` may name Cortex private state, `.git` and credential files; it grants no write there, and each write is decided as above, so a task asking for such a change is planned and the owner is asked instead of the plan being refused. Other Cortex gateway commands follow a separate filesystem policy (see [the command backend](../../project/native-runtime.md#brokered-command-namespace-backend)). "Ask the owner" opens a card on the connected owner client titled `Owner decision: <role> wants to <operation> <paths> because <reason>` with only Allow once and Deny; the engine's request waits until the owner answers, and a denial goes back as the engine's reject option. Each answer is a `NATIVE_PERMISSION_DECIDED` or `NATIVE_PERMISSION_CANCELLED` event with its rule and decider (`owner`, `mode:<access mode>`, `runtime`, `withdrawn:<reason>` or `no_owner_client`) and an owner-decided one also leaves a `permission_receipts` row. A request for a channel-bound MCP tool (the `cortex` gateway or an attached external server, rule `channel_mcp`), which the access mode allows and which re-checks the channel inside the call, is recorded as one `NATIVE_PERMISSION_AUTO_ALLOWED` event (request fields, outcome, rule and `mode:<access mode>` decider) written in one transaction with the channel, session and access-mode checks; every other request keeps its `NATIVE_PERMISSION_REQUESTED` record and its separate decision record. These channel-tool allowances were more than half of all runtime events. A denial is final for the session's attempt: the same request (operation, tool, command text, directory and paths) asked again is refused without a card and recorded as `NATIVE_PERMISSION_AUTO_DENIED` (reason `repeated_after_owner_deny`, decider `runtime`), a request identical to one still open waits for that card instead of raising a second, and the second auto-denial in one turn ends the turn (`NATIVE_TURN_DEGENERATE`, rule `permission_denied`) so the coordinator replans. When the engine declares no command text and no path, the card says so. An OpenCode `execute` request shows its `rawInput.code` as the command. A pause, stop or ended session withdraws it and cancels the engine's request, and a service start withdraws any left open. Neither engine adapter limits how long a permission request may wait. Cortex's own `outside_write` and `outside_command` use the same table and card. A native request without a verifiable operation or target requires an owner decision where the channel can request that operation. Which tools each adapter exposes is listed in [SECURITY.md](../../../SECURITY.md#native-engine-tools). Display titles and raw argument text are never an authority. Channeled engine sessions cannot enable ACP filesystem or terminal bridges.

The project is read-only through Cortex tools for the coordinator, reviewers and
read-only roles. Writing workers' declared scopes coordinate parallel work but do
not restrict the gateway's project write paths. A revoked or expired channel
terminates the process. The one bounded exception is a worker channel revoked by
acceptance of that attempt's own current (non-superseded) result: the 1 s
authority watchdog lets the in-flight turn end for at most 20 seconds, so its
final token report can arrive, before it terminates the engine. The post-result
settlement normally tears the engine down as soon as the turn ends and within 15
seconds (see
[token coverage](../token-and-plan-usage/index.md#coverage-and-interrupted-turns)).
Native tools can still act in that window; late project changes invalidate the
digest-bound review, verification or completion gate. Any other revocation, an
unprovable result cause and explicit cancellation, stop or replanning still
terminate at once.

The engine environment and each `command_run` receive the owner's own
ssh-agent (`SSH_AUTH_SOCK`, only a socket the owner owns), so ssh uses the
host's keys and `~/.ssh/config` at its real path (SSH private key files are
unreadable for confined commands; the agent holds the keys); see
[SECURITY.md](../../../SECURITY.md#owners-ssh-agent).

With the owner's opt-in `ssh-askpass.json`, the
engine environment and each `command_run` also receive the display session and
`SSH_ASKPASS` pointing at a Cortex-generated dialog script mounted read-only.
ssh prompts then appear on the owner's desktop and the answers bypass the model.
See [SECURITY.md](../../../SECURITY.md#optional-ssh-password-dialog).

The pinned Codex adapter is codex-acp 2.6.0 (`@openai/codex` `^0.166.0`);
codex-acp 1.12.0, 1.13.0, 2.0.1, 2.1.1 and 2.3.0 remain qualified. A session with
role instructions also receives the [unified system prompt](../unified-system-prompt/index.md).
The owner's account configuration and credentials are not rewritten.

The optional OpenCode v2 engine is described on the
[OpenCode adapter](../opencode-engine/index.md) page. An OpenCode session is
decided exactly like a Claude or Codex session (see
[OpenCode parity](#opencode-parity)).

Cortex supplies its whole configuration: one `cortex` agent with deny-by-default
permissions (native `read`, `edit`, `write`, `patch` and `shell`, OpenCode's
session, worktree and automation tools, subagents, questions and skills are not
offered: reads, writes and commands go through the gateway's `project_read`,
`project_write`/`project_edit` and `command_run`), and OpenCode's built-in
`opencode.agent`/`opencode.plan` plugins removed (no plugin is loaded). From the hidden owner
configuration it carries only provider definitions and the provider on/off
lists, with configured credentials mounted read-only from memory rather than
placed in the environment. OpenCode opens its native `opencode.db` in place;
Cortex neither extracts database logins nor selects an alternate database.
The native database remains writable for OpenCode session state. With no
built-in primary agent, the installed 2.0.20 ACP catalog waits for `cortex`;
an observation without `cortex` is still rejected, never used to run a
`build`/`plan` turn.
Project configuration
and auto-update are off, and the data directory's `bin` is read-only. MCP tools,
including the Cortex gateway, are reached through its `execute` (Code Mode)
tool; every Cortex MCP call is checked by the gateway. A refused permission ends
OpenCode's turn as `cancelled`; the runtime continues the session after its own
refusal.

<a id="opencode-parity"></a>
### OpenCode parity

OpenCode in any access mode gets the same decisions as Claude and Codex. Checked
against the installed OpenCode 2.4.5 (`opencode acp` driven over ACP with a local
mock model endpoint and a private HOME; no paid call): the model sees the tools
`edit`, `glob`, `grep`, `read`, `shell`, `webfetch`, `websearch`, `write` and
the Code Mode `execute`, and a `permission` entry set to `deny` removes a tool from
that list. Cortex's launch configuration therefore sets:

| OpenCode tool | Configuration | Result |
| --- | --- | --- |
| `shell` | `deny` | not offered; commands use `command_run`, like Claude (`Bash` removed) and Codex (`shell_tool` off). A `shell` request that still arrives is refused (`native_shell`) in every mode |
| `cortex_*` and each attached external server's `<server>_*` (reached inside `execute`) | `allow` | no card; the gateway or relay re-checks channel, role, stage and arguments in the call, as for `mcp__cortex__*` in Claude. A consultant gets no external server |
| `read`, `edit`, `write`, `patch` | `deny` | not offered; file reads and writes go through the gateway's `project_read`, `project_write` and `project_edit` (channel-verified, path-checked and recorded), like Claude's `Edit`/`Write` (and, in a task session, `Read`). Code Mode reaches them as `tools.cortex.project_write(...)` (observed with a stdio MCP server named `cortex`) |
| `glob`, `grep` | `deny` | not offered; searches go through the gateway's `project_search` and `project_glob` (path-checked by the same table below; Code Mode reaches them as `tools.cortex.project_search(...)`) |
| `webfetch`, `websearch`, `external_directory` | `ask` | the Cortex catalogue has no fetch tool, so these stay native: the request reaches `classify` with its real kind (`fetch`; `websearch` is treated as `fetch`) and the declared paths, so the table above applies unchanged |
| `opencode_*` (session move, worktrees), automation, media generation, everything else | default `deny` | not offered |

A Code Mode script that still raises a request is its own `fetch`; it is decided
as a declared native command whose text is the program (Guarded asks, Development
and Auto allow, read-only roles are refused). The one OpenCode tool that cannot be
classified by path, the shell, is the one that is disabled. The parity table of
`permission.rs` (`the_same_operation_gets_the_same_decision_from_every_engine`)
checks the same operation from each engine's request shape in every mode for a
writing and a read-only channel, and the fake-engine fixture
`opencode_session_is_configured_with_the_cortex_tool_permissions` checks the
configuration the OpenCode process receives.

Not identical, by the engines themselves: Codex's `apply_patch` is a native write
tool that Codex has no switch for; Cortex removes it through the launch model
catalogue and keeps it (path-classified) only as the fallback if that fails (see
[Codex](#native-engines)); an allowed gateway call raises no
`NATIVE_PERMISSION_AUTO_ALLOWED` event because OpenCode answers it from the
configuration without a request. OpenCode's `patch` tool is not offered by 2.4.5
and is denied explicitly, as are `edit`, `write` and `read`: with the denial the
model's tool list is `execute`, `glob`, `grep`, `webfetch` and `websearch`.

<a id="access-mode-guarded-and-auto"></a>
## Access mode: Development, Guarded and Auto

Fresh ACP sessions start **Development**, durably recorded with session creation. The existing plugin forwards unrecognized mode ids unchanged; Development has no custom plugin visual in this release. No rendered client claim follows from that source behavior.

Only client controls can select a mode. The additive
`acp_session_access_defaults` record does not backfill old sessions or rewrite
user-wide settings. Pre-task choices persist and win at atomic, idempotent task
binding. `access_mode_events` records initialization and later switches.
Load/reconnect preserves durable choices. Legacy sessions/tasks without a record,
non-ACP task creation, unknown values or unreadable configuration stay Guarded.
No model-facing mode or execution-profile setter exists.

The three modes are trust levels over two axes: where a writing worker may
work, and whether a deletion waits for the user.

| Behavior | Guarded | Development (fresh-session default) | Auto |
| --- | --- | --- | --- |
| Where a writing worker works | project writes; command cwd inside the task tree | host-visible session; eligible non-private host cwd | same as Development |
| Writing-worker `command_run` | `guarded`: host at real paths under Landlock; writes to the checkout, scratch and tool caches; secrets hidden | `development`: as Guarded plus an outside cwd (no profile writes `/tmp` or `/var/tmp`); only Cortex stores hidden | unscoped commands run as the owner via `outside_command`, without a sandbox or argv seal; no owner card for eligible deletions or administrative commands |
| `outside_write` | action-specific owner consent | action-specific owner consent | runtime decides automatically |
| `outside_command` | action-specific owner consent | action-specific owner consent | runs on the full host without an owner card, deletions, administrative commands and live store files included |
| Eligible writer command requests recognized privilege or has a proven pre-launch sandbox failure | routes through `outside_command`; owner consents | same as Guarded | routes through `outside_command`; Auto decides |
| `sudo`, `pkexec`, `doas` or another administrative host action | owner password prompt on the desktop or a paired phone | same | eligible host command approved by Auto; no separate Cortex owner card |
| Declared deletion (`project_delete`, a recognized deletion command, or native delete) | consent card for eligible requests | consent card for eligible requests | no owner card for eligible requests; protected project paths remain refused by `project_delete`, and native tool refusals still apply |
| Reads by ordinary brokered commands | owner-readable inputs exposed by the command profile, no per-read card | same | same |
| Read-only/reviewer `command_run` | `read_only` (Landlock: scratch and caches only, secrets hidden); cwd inside the task tree | `read_only`; eligible non-private host cwd also allowed | unscoped commands run on the host without a sandbox |
| Automatic runtime verification | `read_only` under Landlock, shared network, existing ignored-directory grants | same | same |
| Engine session mode (see [Native engines](#native-engines)) | independent of access mode | independent of access mode | independent of access mode; no bypass or full access |
| Channel, role, revocation, owner deny, review and completion gates | retained | retained | retained |

Ordinary read-only worker and reviewer commands use `read_only` regardless
of mode (outside Auto). It runs on the host at the real paths under a Landlock
ruleset: writes only to a private scratch (TMPDIR, a fresh directory below the project's own `.tmp`), package/build caches and
devices; the owner's keys and credential stores, the project's secret files and
the live Cortex stores are unreadable. Runtime verification and program preflight
use that same profile with the shared network and the existing grants for eligible
ignored checkout directories. Other checkout writes are refused. The owner tool
path, including NVM if present, is visible under the existing read-only rules.
A setup failure does not retry on the host. See [the tool search path boundary](../../../SECURITY.md#host-effects-and-tool-search-path).

An authenticated task channel may request `outside_command` from the main checkout
or a linked worktree. The project directory does not determine host access.
Auto authorizes the host command directly. Guarded and Development present the
exact argv and working directory to the owner. Allow runs that command with the
current user’s permissions. Deny leaves it unexecuted. The separate
`outside_write` file operation requires a writing assignment.

Omitting `cwd` on `outside_command` uses the assigned checkout. A worker in a
private worktree needs a receipt bound to that worktree to verify its check.
Host authorization alone does not establish that binding.

The broker checks the command's working directory or the write target and
refuses symlink aliases; `outside_write` also refuses a target inside the project.
The outside-effect decision classifies private, credential and control-plane paths;
eligible requests follow the current mode, with the live-store restrictions noted
above. On the full-host `outside_command` route there is no command sandbox. Its working-directory check and action decision do not constrain
the payload's filesystem effects; this is an owner-trust route, not containment.

Development is trusted local development, **not a hostile-code sandbox**. Parent protections precede the bound task's grant, allowing host-created worktrees under those parents. Missing or invalid explicitly configured engine-state targets fail closed. Optional locations absent at preparation are not a promise about future files.

Docker resolves paths on the daemon host; existing socket access is already
possible with read-only client mounts. Daemon privilege, rootless/remote context,
host aliases, outside hardlinks, shared process access and arbitrary code can
circumvent direct masks. No privilege escalation, endpoint substitution,
credential copying or daemon installation is implicit. Docker login and
credential/configuration changes are separately authorized work.

Host capability never authorizes deletion, production/shared-system mutation,
publication, credential changes or paid checks. Outside Auto, declared `rm`
commands require gateway consent via `command_delete`; denial starts no process.
In those modes, read-only roles cannot use a declared deletion command.
The gateway preserves argv boundaries: literal `echo`/`printf` arguments containing
`;`, `|`, newlines or `rm` text are not executable declarations. It recognizes
`env`, `sudo`, `xargs` and `exec` argv wrappers, `find -exec`/`-execdir`, and explicit
`sh`/`bash`/`dash`/`zsh` command scripts, including leading script whitespace.
Shell option operands such as `-o pipefail` are skipped before locating `-c`.
Supported wrappers also apply inside explicit shell command positions, including
`sh -c 'env rm file'` and nested `env dash -c 'rm file'`. Simple unquoted
assignment prefixes and command-position control words (`if`, `then`, `elif`,
`else`, `while`, `until`, `do`, `!` and groups) are recognized before argv
dispatch. Examples include `sh -c 'LABEL=fixture rm fixture'` and
`sh -c 'if true; then env rm fixture; fi'`. Quoted/escaped prefix-like words
and ordinary arguments are not shell prefixes. Rejected consent precedes
working-directory preparation, command mounts and process launch.
Shell text remains lexical matching, not complete shell interpretation. The
classifier is not a semantic firewall for interpreters, scripts or Docker effects.
In Workspace Auto, ordinary unscoped commands run on the host as the owner,
including in a linked checkout, with no sandbox, argv seal or owner card. That
route can delete files, run administrative commands or write to the live store.
Managed Codex scoped commands do not use this route. Each Auto host invocation
gets a private directory at `CORTEX_COMMAND_TMPDIR` (also `TMPDIR`, `TMP`, `TEMP` and the tool-specific temp variables) below the
project's `.tmp`, which Cortex removes when the command ends; every other access mode does the same for host commands.
To inspect generated files in a later call, place them at an authorized checkout path and use the project-relative path in `project_read`.
See [project-local scratch](../../../SECURITY.md#project-local-scratch-orchestration-never-writes-the-system-temp). No access mode selects Claude `bypassPermissions` or
Codex `agent-full-access`, and no Cortex Claude or Codex session has a native
shell, so commands go through the brokered gateway tools.

Commands retain cwd/profile/policy provenance. An observed change of the task's access
policy (a mode switch) or of its write denials terminates a host-writable (Development or
Auto) writing-worker command's owned command group with incomplete
`execution_policy_changed` evidence. Read-only commands (every read-only role's command and
automatic verification, which has the `read_only` profile in every mode) and Guarded writer
commands are not stopped by such a change: a read-only command's profile does not depend on
the mode, so its mode switch leaves it running. Revocation/cancellation and timeouts still
stop the group. Neither termination nor switching to Guarded rolls back files,
detached processes, containers, volumes or daemon builds. No incomplete command
is automatically rerun. Earlier explicit Auto workers keep their confirmed
engine mode until they end.

Coverage: the `workspace-service` and `cortex-engine` Rust tests for access mode, development commands and gateway/permission/evidence, and the Landlock cases. Test-only
unjailed launch replacement establishes receipts/cancellation, not containment
or real Docker operation. A Landlock skip is an unverified containment result;
no-paid smoke and source tests do not qualify a rendered client or paid engine.

## Channel and filesystem authority

Before each operation the gateway checks task state, ownership epoch, channel
revocation/expiry and the current running assignment in SQLite. Rights are derived
from that assignment, never from model-provided role, task or capability fields.
Writing workers receive project-wide gateway write authority, except private and
user-protected paths; a declared assignment scope is a coordination work area,
not an enforced project-path boundary. Writers reserve additional paths with
`access_request` before changing them so parallel assignments remain coordinated. A directory
path with one trailing slash (`.next/`) names that directory, and `[`/`]` are literal path
characters (Next.js routes such as `[locale]/[slug]` were always refused before); `*` and `?`
and other non-canonical forms (`dir//`, `dir/./x`) remain `unsafe_path`. An absolute path or
one with `..` is `outside_project`. Every denial carries `guidance` on what to do next, so a
reason code is not read as "the work is forbidden". Generated build/test output (build and cache
directories, test reports, a regenerated type stub such as `next-env.d.ts`) needs no request:
a writer's `command_run` already writes it in Development and Auto, and runtime verification
discards its own generated writes. On 2026-10-21 a worker asked in advance for `.next/` and
`test-results/`, received `unsafe_path` for the trailing slash and stopped without running the build.
Owner deny-write entries come only from an explicit `deny-write: <path>` instruction (bare,
single-quoted, double-quoted or backtick-quoted). Natural-language requests such as "do not
modify X" create no entry, and a value containing wildcard or mask characters is skipped
when parsed. Entries are stored in normalized form and checked after the same normalization
for `project_write`, `project_edit`, `project_mkdir` and `project_delete`, both at dispatch and
at the filesystem effect. An entry stored by an earlier runtime that contains `*`, `?` or `[`
still guards writes: it is matched conservatively as a glob against both the normalized and
the raw path, and the command sandbox keeps every stored entry that exists when a command starts read-only, wildcard or not. An exact entry naming a path that does not yet exist is not bound for commands, so a command can create that path; the gateway file tools still refuse it (see the `.claude` and `.codex` paragraph in `SECURITY.md`).
Writer conflicts recheck after one second and then at four-second intervals, then
receive a runtime grant or denial without a user question. Unsafe paths, owner
deny-write policy and read-only roles receive immediate runtime denials. Retained
old access cards are cancelled; user text cannot grant or override access.
See [the access wait contract](../orchestration/index.md#worker-questions-and-additional-access).
Read-only roles and review stages have no project write grant. Steering revokes
old worker channels before its text is delivered to a model. Scope/replan/escalation
requests are proposals; the replacement plan is validated again.

`project_read` pages text by 1-based line. `offset` is a line number (default 1)
and `limit` is at most 2000 lines (the default and the maximum). `line_numbers`
defaults to true, which prefixes each line with its number and a tab; `false`
returns the raw text. Line numbers never belong in `project_edit` strings or in
`project_write` content. Each text result stays under 24,000 serialized bytes,
counting the duplicated structured copy. `start_line`, `end_line`, `total_lines`,
`complete`, `partial`, `next_offset`, `start_column`, `next_column` and
`truncated_lines` report what was returned. A page returns at most 2000
characters of one line (fewer when the line's serialized text exceeds the inline
budget). A longer line ends its page: it is listed in `truncated_lines`,
`next_offset` names that same line and `next_column` the first character not yet
returned. Passing both as `offset` and `column` continues the line, so following
the cursor returns every character exactly once. A line counts as read only after
all of its segments were returned in order from its first character; a segment
that starts past what was already returned adds nothing. Only the per-line count
of characters returned is stored, never text. UTF-8 regular files
return text and a SHA-256 that identifies the bytes read. A supported image (PNG,
JPEG, GIF or WEBP, sniffed by content, not extension), up to a 5 MiB cap (the
engines' own per-image limit; no downscaling),
returns a real MCP `image` content block plus its SHA-256, byte size, MIME type
and path as text (`file_too_large` above the cap). The same holds for an image at
an absolute host path, which the runtime admits by the access-mode table below
(Guarded asks outside the project) and records like any other host read; such a
read records no coverage. A PDF (by content, up to 20 MiB) returns its text
extracted with the host's `pdftotext` and a note that it is an extraction: the
engines accept no PDF inside an MCP tool result (the Claude adapter forwards
only text and image blocks), so page images and figures are not delivered. When
`pdftotext` is missing or the PDF is damaged the note says so and only identity
is returned. Any other non-UTF-8
regular file returns only its SHA-256, byte size and `binary: true`. A text file
above 16 MB is refused (`gateway_file_too_large`).

`project_search` searches file contents (a Rust regular expression or, with
`literal`, plain text; `glob`, `ignore_case`, `context_lines` up to 5 and
`max_results` up to 1000 refine it) and `project_glob` lists file names by glob
(`*`, `**`, `?`, `[abc]`, `{a,b}`). Both are offered to every role that has
`project_read`, coordinators included, and replace the native search tools of
every engine (Claude `Grep`/`Glob` and OpenCode `grep`/`glob` are denied; Codex
has none). They search the files Git reports as tracked or untracked and not
ignored (outside a Git tree a plain walk skips `.git`, `node_modules` and
`target`), skip binary files, files above 4 MiB and symbolic links, never search
Cortex private state, Git control files or credential files, and cap output at
about 20,000 bytes (`truncated: true`). A `path` inside the project needs no
decision; an absolute path is decided by the same table as an absolute
`project_read` (Guarded asks, Development and Auto allow; one
`NATIVE_PROTECTED_PATH_DECIDED` event each). Neither records read coverage nor
authorizes a write.

Read coverage is kept per channel. Ranges of completely returned lines accumulate
across pages only while the file's digest is unchanged. Only digests and line
ranges are stored, in the runtime request ledger (`project_read_state`), never
file bodies. Coverage is capped at 2048 merged ranges, so a fragmented read
cannot become complete. `full_content_sha256` is returned only when this
channel's coverage of the current bytes is complete. A partial page's `sha256`
is identity only and never authorizes an overwrite. A successful `project_write`
or `project_edit` replaces the path's coverage on that channel with the digest
of the bytes it just wrote, so the channel's next edit of its own result needs
no re-read (the engines' native edit tools behave the same way, and workers
edited twice in a row and were refused `gateway_read_required` before
2026-10-13). The new coverage is complete after a full write or after an edit
of a completely read file, never for `.gitignore` (the runtime adds protected
lines the model did not send); otherwise it is partial and does not authorize
`project_write`. The mutation receipt reports `read_coverage_complete` and
`full_content_sha256` for that coverage. A change by anyone else afterwards is
still `gateway_stale_read`. Copying a digest from another channel, or computing
one outside the runtime, does not bypass this rule.

`project_read` of a permitted missing path succeeds with `exists: false`,
`sha256: "absent"` and `parent_exists`. This is an observation, never permission:
all private-path and no-follow checks still apply, and real OS read failures
remain `gateway_read_failure`. Pass that SHA value directly to `project_write`
for creation; `parent_exists` is informational. A creation also creates every
missing parent directory (mode 0755): each component is created and reopened
through no-follow directory descriptors only after the private-path, write-grant
and user deny-write checks passed for the full path, and a file or symlink
component is refused with `gateway_parent_not_directory` naming it. A non-`absent`
`expected_sha256` under a missing parent is a `gateway_write_conflict` (field
`expected_sha256`, expected `absent`) and creates nothing. `project_mkdir` also
creates missing parents; an existing real directory returns `created: false`, a
file at the path or at a parent component is `gateway_path_exists`, and a symlink
component is `symlink_refused` (never followed). When the target is in scope
but a missing parent is outside it, the tool returns
`missing_parent_outside_assignment_scope` before creating anything.
`parent_depth` gives the denied parent's position in the submitted path,
starting at 1 for the first component from the checkout root. The coordinator
can arrange for the parent directories to exist or authorize creation of each
missing parent. Plan preflight checks concrete write scopes
against the available checkout and allows an ordered writer to prepare a
missing parent.

`project_write` replaces the whole content of one file and never appends. An
existing file requires `expected_sha256` equal to `full_content_sha256` from
complete coverage on this channel. A partial read, a hand-supplied hash, or
`absent` for an existing file is refused with `gateway_complete_read_required`,
`gateway_stale_read` or `gateway_write_conflict`, and nothing changes. The
receipt reports `previous_size_bytes`, `size_bytes` (also as `byte_count`),
`previous_lines`, `new_lines`, and `drastic_shrink` when the new size is below
half the old one. A shrink is visible in the receipt and is not refused on its
own; complete coverage is still required.

`project_edit` applies one to 64 ordered exact replacements (`edits`, each with
`old_string`, `new_string` and an optional `replace_all`) atomically. It needs a
prior text read on this channel whose digest still matches the file; a partial
page is enough. With no prior read it refuses with `gateway_read_required`, and
with a stale read it refuses with `gateway_stale_read`. Each `old_string` must be
nonempty, must differ from its `new_string`, and must match exactly once unless
`replace_all` is true (`gateway_edit_not_found`, `gateway_edit_not_unique`,
`gateway_edit_no_change`). Matching is exact, including whitespace, and
overlapping occurrences count as ambiguous. Edits apply in order to the evolving
text. The file changes only if every edit succeeds, through the same atomic
writer `project_write` uses. An append replaces a unique tail anchor with itself
plus the added text. The result carries `edits_applied`, the new `sha256`, the
size and line receipt, and a bounded unified diff (`diff`, `diff_truncated`;
small before and after texts are included when they fit). Presentation uses the
exact committed content, including any active-channel rule appended to the root `.gitignore`;
an edit whose removed rule is restored therefore reports no deletion. Before
calling the diff matcher, combined input is capped at 32,000 characters and the
before/after line-count product at 250,000. Above either budget the edit still
commits, but returns an empty `diff`, `diff_truncated: true` and
`diff_omitted: "input_budget"`; hash, size and line evidence remain available.
Presentation is computed before the filesystem effect. `project_edit` refuses
links, binary files and results above 16 MB.

### Read-precondition recovery

`gateway_read_required`, `gateway_complete_read_required` and `gateway_stale_read`
are recognized non-authorizing preconditions, with `write_state: rejected` on the
MCP error response. No file mutation occurred. They do not require an owner
question, access request or extra approval when the existing assignment and
authority already cover the change:

1. Read the current target with `project_read` on the same channel. For whole-file
   replacement, finish all non-truncated pages and use `full_content_sha256`.
2. Build a valid exact edit or complete replacement from that current content.
   Rebuild a stale patch; never blindly retry it or overwrite concurrent work.
3. Follow the live tool's delivery-key rules below: a keyless precondition failure
   has no replayable effect; a failed explicit key retains its rejection and
   needs a fresh key for the corrected proposal.

These corrections grant no authority. Real access, channel, role, scope,
private-path and policy refusals remain final; never reach the denied effect via
another tool, shell, channel or worker. A read can itself be denied; stop that
route rather than reclassifying it as a missing-read precondition.
The existing digest, coverage and exact-match guards remain authoritative.
`project_files.require_read` and `gateway._edit` enforce these guards; shared tool
discipline (for roles that edit files), the writing-worker prompt in both
unified-prompt editions and writer recovery capsules distinguish this workflow
from an authorization refusal. No new error taxonomy or retry
engine is introduced.

Focused regressions are in the `cortex-engine` gateway and `workspace-service` Rust tests. They exercise real channel dispatch
and stdio recovery without creating a question or consent request; their scripted
calls and instruction checks do **not** prove real-model compliance. Requested
live CLI qualification must use a fresh stamped runtime and exact session
bindings; checkout edits do not hot-upgrade an existing session.

### File-action delivery keys

`project_write`, `project_edit`, `project_mkdir` and `project_delete` accept an
omitted `request_key`: the runtime derives a stable operation/payload hash scoped
to the channel. Identical keyless retries of actual effects reuse the retained
result before checking CAS,
creating a directory or asking for deletion confirmation. Different payloads
are different actions; an intentional repeat of the same payload after other
changes needs a fresh explicit key. A pending/unknown receipt still refuses replay.
`project_delete` requires the exact existing SHA-256, supports binary files and
checks their raw-byte SHA-256 before unlinking, including after the owner's
confirmation when required. A refusal before any possible side effect keeps no replayable
auto-key receipt, so an identical keyless retry can succeed after correction. An
explicit key retains the refusal with its structured code, field and hint; use a
new explicit key for the corrected action. A declined or unavailable deletion
confirmation (`deletion_not_confirmed`) is retained under either key, so an
identical retry is refused again without asking twice. File operations use no-follow directory descriptors and
reject symlinks and private components `.cortex` and `.git`.
The retained `deletion_not_confirmed` receipt is also consumed by failure
classification as evidence of an attempted operation. It changes neither the
permission decision nor the file state: the delete remains refused and no
success or path-change evidence is inferred.
project's `.claude` and `.codex` follow ordinary project file rules. A private path is refused before anything else, so a deletion there
never asks the user first. `draft_write` accepts only the exact owned, unpublished
draft ID and marker. Publication rechecks channel authority inside its
transaction; published reports are immutable.

### Project skill links

`project_skill_link` is the guarded way to expose
a shared skill to Claude. A writing worker can also change `.claude` with the
ordinary file tools and commands; the operation adds source verification and
collision protection. It creates or removes exactly one directory
symlink, `.claude/skills/<name>` -> `../../.agents/skills/<name>`, so Claude
Code (which loads project skills only from `.claude/skills`) sees a skill kept
in the shared `.agents/skills` directory.

- Who: any worker whose assignment may write; no particular declared scope is
  required because writers receive whole-project authority. The coordinator,
  consultants, reviewers and read-only roles are refused and are not offered the
  tool. A user-protected path matching the link refuses it.
- `name`: 1-64 lowercase letters, digits and single hyphens
  (`skill_link_name_invalid`); it is never a path.
- `link` requires `.agents`, `.agents/skills` and `.agents/skills/<name>` to be
  real directories in the project (no symlinked component) and `SKILL.md` a
  regular file (`skill_source_missing`). `.claude` and `.claude/skills` must be
  real directories and are created when absent; a symlinked or non-directory
  component is never followed (`skill_link_parent_unsafe`).
- Existing entry at the link path: the exact link is left unchanged
  (`changed: false`); a regular file, directory or other non-link is never
  replaced (`skill_link_collision`); a symlink with a different target (stale or
  foreign) is refused with its exact text (`skill_link_occupied`) and replaced
  only when the call passes that exact text as `replace_symlink_target` and
  receives replacement consent (Auto answers itself;
  `skill_link_replace_not_confirmed` otherwise). A mismatched text never
  reaches the user (`skill_link_conflict`); the link is observed again
  after confirmation and replaced atomically.
- `unlink` removes only the exact managed link (`skill_link_not_managed`
  otherwise, and `changed: false` when absent); the skill in `.agents/skills`
  stays, so it is not a deletion and asks no confirmation.
- Git: the link text is relative and inside the project, so Git stores it as
  a symlink (mode 120000) that resolves in every clone. A `link` result carries
  `git.link_ignored`/`git.source_ignored` from a read-only
  `git check-ignore --no-index` run with a cleared environment and the owner's
  global and system Git configuration disabled (so it reads the project's own
  `.gitignore` files and `.git/info/exclude`, not a global `core.excludesFile`),
  or `null` outside a checkout or when Git cannot run. The operation never edits
  `.gitignore`, stages or commits. On routes that offer it, `project_git`
  status/diff can show the link.
- Receipts: like every gateway mutation it has a durable started receipt; a
  failure after a directory or link may have been created is an uncertain
  outcome that is never re-executed automatically.

Covered by the `workspace-service` Rust tests.

`command_run` in Guarded and Development requires a kernel with Landlock and has
no silent unsandboxed fallback; Auto runs it on the host. Its effective rules depend
on [access mode](#access-mode-development-guarded-and-auto).
Writing workers' Guarded commands use real HOME with writable tool caches; in
Development the same places (no profile writes `/tmp` or `/var/tmp`). Read-only
roles always use the read-only profile described in the access-mode table. Both filter Cortex/credential environment
variables and retain validated owner SSH-agent access and shared network
and keep the project read-only except for writing workers, who receive the
whole project writable regardless of their narrower declared coordination work
area; reviewers and read-only roles receive no writable project paths. `.cortex` is
hidden outside a writer's checkout (inside it, the live store files are sealed by the argv check); `.codex` and `.claude` are ordinary project paths;
the project's `.git` is visible
(see below). A command is bounded by an absolute (not output-idle) deadline of 1200
seconds unless it sets `timeout_seconds`, and is killed when that deadline passes, on
an owner stop, or when authority is revoked. A started or uncertain payload is not
replayed on the host.

Sandbox preparation is bounded but tolerant of a busy host: the service waits up to 60
seconds for each step reported by the per-command supervisor, the Landlock probe up to 20 seconds and the git ignored-path query up to 30 seconds (each step is normally
well under a second). Exceeding a bound still refuses before launch with
`native_command_sandbox_unavailable`; the receipt is settled as never launched, and the
tool's hint tells a read-only role that nothing ran and the identical command may be retried once.
Only the supervisor's trusted pre-launch failure evidence can trigger a writer's
[host reroute](#host-rerouting-and-the-sudo-password-prompt); a timeout or missing
status that leaves execution uncertain is not enough.
Such a never-launched call does not keep an earlier failed check open (see
[check history](../orchestration/index.md#check-history-and-current-outcome)).

A program inside a command may still find its own namespace sandbox refused by the
host policy (for example a rootless container runtime or a Chromium/Electron sandbox
under Ubuntu's user-namespace restrictions). When the retained output (its first 64 KiB or its last 64 KiB)
shows one of these refusals, the settled receipt carries `nested_sandbox`
(`code: nested_sandbox_denied`, the matched signature, and whether `outside_command` is
offered to the command's profile). The sandboxed receipt's outcome, exit code and evidence
are unchanged. The receipt carries only this advisory hint: nothing is rerun automatically
on the host because of it.
A task channel can inspect the completed command’s effects and request the remaining
host operation explicitly, including from a read-only assignment. The signatures are a nested bubblewrap's, `unshare`'s, a rootless
container runtime's `cannot clone` and Chromium's `No usable sandbox!` messages. A nested
Cortex reports its own `native_command_sandbox_unavailable` or
`native_verification_sandbox_unavailable` code instead and is not matched. Signatures in the
middle of a larger output are not scanned (`nested_sandbox_hint` in
`crates/workspace-service/src/native_command_handles.rs`).

<a id="host-rerouting-and-the-sudo-password-prompt"></a>

### Outside commands and the sudo password prompt

An eligible writing worker’s recognized privilege request (`sudo`, `pkexec`, or
`doas`) is routed through `outside_command` before a sandbox launch. The runtime
can also route a sandbox failure to the host once if the supervisor proves that
the payload never started. The pre-launch receipt links the derived `<key>.host`
request, so replay returns the same host receipt without executing twice. Started
or uncertain runs are not replayed. Read-only roles and the runtime verifier never
use this reroute. Both direct and rerouted host commands ask in Guarded and
Development; Auto decides automatically.

A coordinator or worker can use a separate `outside_command` when a task needs
the real host, for example to use a host service or run a nested sandbox.
Guarded and Development ask for that command, and Auto authorizes it directly.
The request receipt records the decision and the outcome. A refused operation
remains unexecuted. Runtime verification continues to use its verification profile.

The host preflight records `password_needed` when `sudo -n true` fails.
For an authorized privileged operation, the worker can request plain `sudo` through
`outside_command` and check its outcome in the command receipt. An owner restriction
on a particular operation stays attached to that operation.

`sudo` on the host asks the owner. Each host command gets a private askpass route
(`SUDO_ASKPASS`, a `sudo` shim first on `PATH` that adds `-A`, a per-command socket and
token). The service accepts only its own helper started by a root `sudo` and opens a
"Password for sudo" prompt naming sudo's command line, cwd, project, task and worker on
the desktop and on paired phones ([screens](../../cortex-workspace/SCREENS.md#sudo-password-prompt)).
Only that command waits. A cancel, 10 minutes without an answer, or the command ending makes sudo fail normally. The receipt's `sudo_prompts` lists outcomes, not passwords. `sudo -n` never asks.

**This time only** sends the password to that prompt without saving it. Choosing 1, 3, 8 or 24 hours also remembers it in encrypted service memory for this task, with a fixed deadline. On a later eligible prompt, check the command and challenge and select **Use saved password** to send it once; nothing is sent when the card opens. If that invocation asks again after saved use, Cortex forgets the used entry and offers manual input without diagnosing the reason or retrying the command. Passwords never enter the store, events, receipts, output, or model context. A paired phone may send, remember or use a saved password only while **Passwords and tokens from phones** is on (default on).
See [SECURITY.md](../../../SECURITY.md#owner-password-for-sudo-askpass-and-outside-commands)
for the trust boundary (`native_askpass.rs`, `native_commands.rs`). When the task lacks
access instead (a GitHub, Codex or Claude login, or sudo), the owner gets an owner action
card (`native_owner_actions.rs`); see
[owner actions](../../../SECURITY.md#owner-actions-sign-ins-and-pasted-tokens).

A settled receipt whose retained output shows a program that could not be found
(the supervisor's `cortex: execvp NAME: No such file or directory` with exit 127, or exit 127 with a shell's
`not found`/`command not found` or `env`'s `No such file or directory`) carries
`missing_program` (`code: program_not_found`, the program when it is a plain short name,
the search path it was looked up on and what to do). It is advisory like
`nested_sandbox`: the outcome is unchanged and nothing is rerun
(`missing_program_hint` in the same file).

A launch that never released its payload (`failure: command_not_started`) names why
in the receipt's `cause`: `sandbox_unavailable:<reason>` with the sandbox's own fixed
reason (for example `setup_timeout`, `landlock_unavailable`, `landlock_probe_failed`,
`project_tree_limit`), `sandbox_preparation_timeout` when the supervisor did not answer
within 60 seconds, `supervisor_exited`, `supervisor_spawn_failed`, `store_busy` or
`store_unavailable` when the store refused the authorization or handle commit,
`refused:<code>` for another refusal (for example `refused:access_changed`), or
`call_ended_before_release`. Preparation stage durations (milliseconds) and the
scanned entry count are numbers only: they are recorded on the `NATIVE_COMMAND_PROCESS`
event of a launched command (`controls_ms`, `secrets_ms`,
`rules_ms`, `probe_ms`,
`preparation_ms`, `authorize_commit_ms`, `bind_queued_ms`) and on the
`NATIVE_COMMAND_FINISHED` event's observation of a command that did not start; a
finished command's observation records `process_ms`. They are never part of the tool
reply.

On the existing host command routes, a bare program name is looked up on
the project's `.venv/bin`, `venv/bin` and
`node_modules/.bin`, then on the owner's
[tool search path](../../cortex-workspace/maintenance-and-controls.md#tool-search-path):
the `PATH` the Workspace service reads from the owner's login shell, folders
the owner added, then the existing usual per-user tool folders it still lacks
(`~/.local/bin`, `~/.cargo/bin`, the default nvm or fnm Node, Volta and the others
listed there), then the system folders, validated as [SECURITY.md](../../../SECURITY.md)
describes. Any
other search entry inside the project is dropped. No mount is added for these
folders: ordinary command profiles already show the host filesystem (with private stores
masked), so a tool folder and its symlink targets are readable with exactly the
write access the profile already gives, read-only for read-only roles. The final
verifier and its program-availability check use this same search order and
read-only host view, with networking disabled for both.

An approved `outside_command` (including a rerouted `command_run`) supplies the
owner's validated tool path to the host process and its children. The private
sudo shim precedes that path when present. A failed exec reports
`executable_or_interpreter_not_found` or `exec_permission_denied` when the OS
returns that error. A program that starts and fails retains its actual exit code.

The original MCP call's [pre-launch fence](../failures-and-cancellation/index.md)
also applies to a `command_run` rerouted to the host. A queued or preparing
command still needs current authorization and a live launch budget. This is a
limit on when Cortex may start the payload, not a way to grant access, reorder
mutations, or stop a command already released to its supervisor.

See [stopping one worker command](../steering-and-questions/index.md#stop-one-worker-command-with-a-reason). A worker that repeats a host request (a redelivered tool call, including a `command_run` rerouted to the host) while its first launch is still observed is never answered `outside_outcome_unknown` and never relaunches the command: with `allow_wait` it receives the running `tool_call_ref` of that single launch to pass to `command_wait`, otherwise a pending reply bound to the same request whose terminal receipt the runtime delivers. Copy the reference and choose a fresh request key for the first wait. Reuse that wait key only for an identical retry. An already-settled command returns its retained outcome immediately without starting a continuation. A refused Cortex tool call keeps its refusal code in the worker's activity record even when inline read pages or further blocks follow the refusal in the same reply: the code is read from the leading JSON value of the reply text, which is the refusal envelope, so the record does not fall back to `engine_reported_failure_without_code`. `timeout_seconds` advertises only a minimum of 1 on `command_run` and `outside_command`. Ordinary `command_run` defaults to 1200 seconds when timeout is omitted (`DEFAULT_COMMAND_TIMEOUT_SECONDS` in `native_command_handles.rs`); exceptional `outside_command` defaults to 600 seconds, and a `command_run` rerouted to the host keeps its own timeout or 1200. A timed-out receipt carries `timeout: {limit_seconds, default}` and a message. The limits are absolute elapsed deadlines, not output-idle timers; a stop sends SIGKILL to the owned process group, with two seconds for output drain, and a descendant that left that group is not covered. A surviving outside-command output pipe keeps its scratch directory until the pipe closes. The retained output freezes at settlement. An incomplete drain is recorded separately from the primary stop reason. Keep long-running operations in the foreground and use the returned command wait reference. Preparation before launch has a separate 60-second bound per supervisor message, and an external MCP exchange a separate 300-second bound. The current Rust tool schema advertises no maximum for `timeout_seconds`; the runtime does not implement the former documented ceiling. This is not a guarantee that arbitrarily large values are supported. An invalid argument is refused on its exact field (`invalid_arguments`) before anything starts. A failure once the command may have started (for example its retained output could not be written), or an unexpected runtime exception, is `storage_error` with `write_state: uncertain` and `field: cause` naming the exception class (plus an `OSError`'s reason); the traceback goes to the engine's stderr log, and the request key is fenced so it is never re-run. Automatic verification uses the host-visible `read_only` profile in every mode, with networking disabled and a private scratch below the project's `.tmp`. Inside the checkout, only writes to existing Git-ignored directories (such as build and dependency directories) can persist; other checkout writes are discarded or refused. Git metadata stays read-only. A check cannot establish a pass if it fails, its output is incomplete or the project digest changes. Reviewers may reuse only eligible `read_only` checks, not a writing-worker profile. Profile eligibility and gap closure are described under [check history](../orchestration/index.md#check-history-and-current-outcome).

### Git and tool state

Git run by a writing worker through `command_run` (no Cortex engine session has a
native shell) updates the project's own repository, so commit, branch, switch, stash,
merge and other operations that change only repository data work (the tests
cover commit, switch, stash and merge; fetch/push additionally need the owner's
network credentials and are not covered). This applies only when the project root
is itself a checkout (a `.git` directory, or a linked worktree's `.git` file) and
the whole project is granted (`.`, `**` or `**/*`, not `*` or a collection of
narrow file/directory grants). Development/Auto writing-worker `command_run`
now permits these repository-data writes consistently for ordinary repositories
and linked worktrees. Existing submodule repositories beneath `modules/` also
receive data grants; their containers and configuration remain protected.
A standalone submodule is not a supported logical project root; run its Git
commands from the superproject. Narrow grants, read-only roles, reviewers,
runtime verification and runtime-owned Git observations retain read-only metadata.

The table describes whole-project writing grants. Commands get
`core.hooksPath=/dev/null` and `core.fsmonitor=false` only where Cortex itself runs
Git (`project_git`, runtime observations); these are defaults, not protection
against arbitrary owner code. Under Landlock a writer's checkout is one open write
tree, so Git control files inside it are not separately protected:

| Path | `command_run` (writing worker) | `project_read` / `project_write` / `project_edit` / `project_delete` |
| --- | --- | --- |
| The checkout's `.git` (data and control files) | writable | denied |
| A linked worktree's common Git directory outside the checkout | read-only (linked-worktree commands are read-only) | denied |
| The project's `.git` for reviewers and read-only roles | read-only | denied |
| Release and Dev home store roots | masked by isolated profiles; an unscoped Auto `command_run` runs as the owner on the host | native requests identify the database, sidecars and lock files as live-store targets; direct writes to the live home database are refused |
| Project `.cortex`, `.cortex-dev` marker and legacy directories | hidden outside a writer's checkout; inside the checkout the existing argv check protects declared live store targets in Guarded and Development | private paths follow the access-mode decision; project gateway writes, edits and deletions refuse live-store names in every mode |
| Project-side migration backups | hidden in isolated profiles, including within an open write grant | private paths follow the access-mode decision |
| The Dev owner and workspace state files | hidden for read-only roles | denied |
| The project's `.codex`, `.claude`, `.agents`, `.github` | writable subject to grants | ordinary project file rules (see also [Project skill links](#project-skill-links)) |
| Tool state in the project (`.venv`, `node_modules/.cache`, `target/`, `build/`, ...) | writable | allowed (ordinary project files) |

`project_git` is a read-only Git observation (`status`, `diff`, and the history reads `log`, `show`, `cat_file`, `blame`, `ls_files`; revisions never start with `-`, paths follow `--`), offered identically to every role except the consultant and to every engine, not a Git write route or a command
verification receipt. In the main checkout it clears inherited environment and
disables global/system Git configuration, optional locks, hooks and fsmonitor;
diff also disables external diff and text conversion. It probes repository
filter keys and disables detected filter drivers, including Git LFS when
detected. Expect no LFS pointer normalization from this view.

Tool state needs no list: a writing worker's grant is the whole checkout. No
snapshot, overlay or hard-link detachment is prepared: a project file hard-linked
to a file elsewhere (a uv `.venv` or pnpm store) is written through that link, as
in the owner's terminal. Preparation never walks the project. The project's secret
files are hidden only from read-only roles and from Guarded commands whose grant
is not the whole checkout (inside an open write grant Landlock cannot protect them,
so none is looked for). For those, the service keeps an index of each checkout's
secret files from a walk that skips `.git`, `.cortex`, `target`, `node_modules` and
virtual environments and is bounded at 2,000,000 entries (`project_tree_limit`). The
first such command of a checkout in a service process waits for that walk. Later
ones use the last finished walk plus a fresh read of the checkout's top level, and
the walk is refreshed in the background. A secret file created below the top level
after the last finished walk is therefore hidden from the command after the next
one, not from the next one. The rest of the ruleset follows the ancestors of the
hidden paths only.

A command's payload also never waits for the project digest or the dirty-path
listing that bind its check evidence and its change record. Both run beside the
preparation and the launch. When they finish before the payload is released (the
usual case), they are exactly the launch state. When one is still running at the
release, a sweep of inode change times (ctime, which an unprivileged process cannot
set back) from the release instant runs as soon as it ends. The sweep covers every
deliverable path, every directory outside wholly ignored trees, and Git's index,
HEAD, current ref and exclude file. A quiet checkout keeps the observation. Any
change drops the digest, so the check binds no revision (as when the digests before
and after differ). For the change record, changed paths and the listed paths in
changed directories are attributed to the command, and every listed path is
attributed once Git's own state moved. A sweep that cannot vouch (a nested checkout,
too many entries, a failed read) makes the record incomplete. One limit is new: an
untracked file that existed at the release and was deleted before the overlapping
listing read its directory is not named. The digest now skips Git-ignored files,
which never fed it. The finish observation records how the "before" observation
ended (`before_observation`: `none`, `before_release`, `overlapped` or
`overlapped_changed`, with `before_observation_ms`, `before_sweep_ms` and
`before_sweep_reason`).

## External MCP

Servers added through the [MCP Marketplace](../mcp-marketplace/index.md) are ordinary registry entries: grants come only from the owner's confirmation at install, never from catalog metadata or annotation hints. Probe and install reject a repeatable directory that overlaps the package's writable cache; the directory is saved as a read grant only. Catalog npm uses a fixed procfs prefix and inert user/global config paths, not the writable cache or the launch directory, for configuration lookup. This does not add any path grant.

Only the owner-global registry may grant external servers. Project files cannot
install a server. Each enabled entry must list exact `allowed_tools`; optional
`read_paths`, `env` and `network` are explicit administrator grants. Read-only roles
can invoke only the subset named in `read_only_tools`. MCP annotations never grant
rights. Coordinators receive no write-capable external tools: their grants are
narrowed to `coordinator_tools` (or `read_only_tools` when unset), and a server
with none of those is not attached to a coordinator. Each session start reads the
owner registry once and both launches and authorizes its servers from that read,
so an entry added after the project was opened applies without a restart.
The separate configured-worker inventory is a bounded discovery hint, not a
grant or proof of successful access. Delegation is appropriate for a capability
outside the coordinator role, never as a fallback around a denied action.
Built-in worker command/read-search discovery does not depend on external MCP
configuration. Its role-offer hints confer no access; project path reservations
are not outside grants, and safe host-history discovery must not resume an agent.
A path a confined command cannot read (a hidden secret or store) is not proof of
host absence. Authorized host-only reads/searches can
use the `outside_command` consent route when offered to a writing worker.
Where the route is unavailable, report the capability gap. This does not
relax masks or permit retrying a denied operation. Executable no-paid fixtures
exercise allowed, denied and genuinely missing host reads without a sandbox;
Landlock-dependent checks remain unverified wherever Landlock is unavailable. See
[capability-based delegation](../roles-and-delegation/index.md#capability-based-delegation).

The engine receives a private broker endpoint, not the original executable or
credentials. The runtime proxy starts the server under its Landlock ruleset (the real filesystem
readable except the owner's secrets, the project's secret files and the Cortex
stores; writes only to its write grants, worker scopes and private runtime
directory; the shared network),
filters discovery and calls, rejects server-initiated sampling/elicitation, binds
request receipts to the actual channel and kills the child on revocation. A partial
JSON line has the same deadline as a complete response. An unresolved receipt
blocks replay. Read-path grants are validated but grant nothing extra: every non-secret path is readable.
A worker scope that does not exist yet is not granted to the server. An optional
server that cannot be attached safely, or that exits before the session is
created, is withheld from that session only, with a recorded reason
(`NATIVE_EXTERNAL_MCP_WITHHELD`) and a timeline note; the task keeps running.

The owner may opt a server out of that sandbox with `"containment": "none"` on
its entry, or for every entry without its own value as the registry default.
Such a server runs with the owner's full user authority: no Landlock, and its
path grants, `network` flag (never enforced) and runtime-directory
variables are not applied. Only its tool grants, the channel-bound relay and the
process-group stop at session end still apply; a daemon that detaches from that
group is outside Cortex's kill guarantee. Settings shows such a server as
**No sandbox** and offers the **Run without the sandbox** switch per server.
See [native external MCP boundaries](../../project/native-runtime.md#external-mcp-boundary).

## Evidence limits

The no-paid suite exercises real Linux sandboxes, real MCP subprocesses, protocol
peers and installed startup/configuration surfaces. It cannot prove a GUI client
rendered a permission choice or that a paid model obeyed its advertised tools.
See [verification status](../../project/verification.md),
[security](../../../SECURITY.md).

## Runtime store ignore protection

A writable store initialization creates the missing `<store>/.gitignore`
with `*` and leaves an existing file alone. Initialization does not edit the
project root `.gitignore` or `.git/info/exclude`.

When `project_write` or `project_edit` writes the checkout root `.gitignore`,
the gateway appends the active channel's rule (`/.cortex/` or `/.cortex-dev/`)
only if no line already equals it. An existing match is not moved to the end,
so review later patterns for negations. The returned hash describes the bytes
actually written. An allowed `project_delete` of this file replaces it with
just the active channel's rule and returns `deleted: false`.

Native edits, patches and shell edits do not get the project gateway's
`.gitignore` rule handling. The runtime does not repair their changes after a
command or when a result is submitted. If an edit removes or overrides the rule,
check and restore it before staging. Ignore rules are not access controls: they
do not protect files that are already tracked or added with `git add -f`. The
gateway's ignore handling does not delete runtime data, untrack files, stage, or
commit.

Focused no-paid checks:

```bash
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service -p cortex-core
```

### Registered Basic Auth checks

The owner can register an exact HTTPS URL and a project-local reference name from a terminal:

```sh
cortex-workspace-service register-command-credential /absolute/project staging https://staging.example.org/health
```

For Workspace Dev use `cortex-workspace-service-dev`. Enter the login and password at the two hidden prompts. Each accepts up to 512 printable ASCII characters without spaces, double quotes, backslashes or hash signs. The login also excludes colons. Repeat the command to rotate the registration. The URL supports HTTPS on port 443, a DNS hostname and a simple path.

From the registered checkout root, the host command tool accepts two fixed operations:

* `["cortex-credential", "http-status", "staging"]` sends a HEAD request to the registered URL with Basic Auth. It reports the HTTP status, with exit zero for 2xx. Redirects and proxies are disabled.
* `["cortex-credential", "tracked-scan", "staging"]` checks the current Git index for the password or the Base64 encoding of the login/password pair. Exit zero reports absence, exit one reports a match and exit two means the check was unavailable. Unstaged files, other revisions and repository history are outside this check.

Host command permissions still apply. The private file lives at `$XDG_CONFIG_HOME/cortex/command-credentials/<channel>/<project-id>/<reference>/.netrc` (default configuration root `~/.config`), with mode 0600 under owner-only directories. The owner can revoke the reference by removing this file.

Direct curl invocations carrying Basic Auth in their arguments are refused before command history or consent cards are created. Registration and rejected curl credentials record private HMAC-SHA256 tags for the password, login/password pair and Basic encoding. A subsequent direct Git grep for the same literal is refused across service restarts. Ordinary literal and regular-expression searches remain available. Searches for credential fields still receive the existing refusal because their output can contain credential-bearing lines.

The publication check also looks for those values inside prose, including plan objectives, worker reports and final submissions. Cortex refuses a contaminated submission before publishing it. Resubmit the complete corrected text with the reference name. The executor checks assembled assignment briefs, review packets and outgoing text before delivery. In a project with protected values, Cortex checks the coordinator's streamed fragments together before displaying the message. A withheld message appears as an explicit notice. An incomplete scan cannot certify a submission.

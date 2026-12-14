# OpenCode v2 outgoing adapter (optional)

OpenCode remains an optional outgoing engine. Native account state stays in place;
this is not a recommendation to copy logins, move the database or enable new routes.

## Current Rust launch boundaries

- **Task and short text:** the engine starts directly as the owner (`opencode acp`).
  Every launch carries Cortex's OpenCode configuration in `OPENCODE_CONFIG_CONTENT`
  (`cortex_engine::environment::opencode_config_content`): the one primary agent
  `cortex`. Task and short-text sessions use `agent.cortex.prompt` to load
  their system instructions from a private file. The owner message and the
  bound checkout's `AGENTS.md` travel in ordinary task context.
  `build`, `plan` and `title` disabled, the two built-in agent plugins removed,
  every tool call asking, `task`, `question` and `skill` denied, plus
  `OPENCODE_DISABLE_PROJECT_CONFIG=1` and `OPENCODE_DISABLE_AUTOUPDATE=1`. It layers
  over the owner's own configuration, which keeps defining their providers and
  logins. Without it OpenCode 2.4.5 offers only `build` and `plan`, so the runtime's
  mode check refused every start with `restricted_mode_unavailable` and the
  coordinator or worker launch was retried until the task blocked. Verified binary
  selection and ACP mode checks are not an OS filesystem jail.
- **Catalogue:** the separate verified launch runs on the host under Landlock:
  writes only to its private scratch, the OpenCode data directory (not `bin`)
  and the owner's tool directories; the owner's keys and credential stores stay
  unreadable (OpenCode's own sign-in excepted). Its configuration comes from
  Cortex's import (`XDG_CONFIG_HOME` points at the scratch), not the owner's files.
  It reads the **v2 API**, not an ACP session: the launch is `opencode serve --hostname
  127.0.0.1 --port 0` with a random Basic-auth password in
  `OPENCODE_SERVER_PASSWORD`. Once `/api/agent` lists the `cortex` agent (the
  configuration has settled, about 0.7 s), one `GET /api/model` (read until two
  consecutive answers agree) and one `GET /api/provider` give every model, its
  effort `variants` and its `limit.context`. A model is offered as
  `provider/model` with the efforts `variants` plus `default`, exactly the `effort`
  values an ACP session reports for it. The context window is published as the
  entry's `context_window_tokens`. The former catalogue switched an ACP session to
  every model in turn (one confirmed `session/set_config_option` per model, 191 for
  the owner's configuration) and failed entirely when one switch was not echoed.
  A catalogue read takes about 1.6 s against the installed 2.4.5. A server whose
  agent list never shows `cortex` still refuses the snapshot
  (`opencode_cortex_mode_not_advertised`), and an install whose `/api/info` version is
  not qualified is refused.
- **Version check:** a separate Landlock probe uses a throwaway HOME and writes
  only its scratch. It does not need a native database grant.

The catalogue and version implementations are in
`crates/workspace-service/src/machine/config_opencode.rs`; the session launch is in
`crates/cortex-engine/src/engine.rs`. These source boundaries are not evidence of
installed per-engine filesystem isolation. The intended future exception is the
combined native database and its necessary sidecars for the adapter and
catalogue only. It is not an authorization for sibling files or metadata,
ordinary commands, other engines or helpers.

The sections below retain the former Python adapter description and historical
qualification. In particular, engine-jail, process-secret and launch claims
there are not current Rust guarantees. Do not use the old setup recipes as
qualification steps.

## Onboarding

1. Install OpenCode with its own installer (the binary normally lands in `~/.opencode/bin/opencode`) and log in once in a terminal: `opencode auth login`. The login is stored in `~/.local/share/opencode`: OpenCode 2.x keeps it in `opencode.db` there, while the connection state still checks for the `auth.json` marker that OpenCode 1.x wrote.
2. Cortex requires that directory to be private. If `status` or the step below reports the connection `invalid`, run `chmod 700 ~/.local/share/opencode`. Cortex never changes it for you.
3. Register the connection only after explicitly choosing to enable this optional engine. If it is not available in your host, use the setup CLI below. Onboarding requires an explicit opt-in, never copies the existing owner login, and does not change routing. When the Settings panel is reachable, a successful “Enable OpenCode v2” shows a banner naming the connection’s exact next step (for example, making the login directory private) directly from the onboard response; it never shows the credential directory’s path, since Cortex never surfaces credential paths to the plugin layer. The Engines group under Connections also lists OpenCode's status, but offers no Add connection for it; “Enable OpenCode v2” is its only Settings onboarding. Cortex never downloads OpenCode.

```bash
scripts/cortex-owner-tools.sh add-opencode-connection
# or, for a specific binary (and an optional display name):
scripts/cortex-owner-tools.sh add-opencode-connection --binary /absolute/path/to/opencode --name <name>
```

The setup step looks at `--binary`, `$CORTEX_OPENCODE_BINARY`, `~/.opencode/bin/opencode` and `opencode` on `PATH`, in that order. Each candidate is resolved to its real file, then checked:

- the path must be absolute and have no symlink component;
- the file must be owned by you or root and writable by nobody else;
- its version, read by `opencode --version` inside a network-less sandbox with a throwaway HOME, must be in the `2.x.x` range.

The connection references your own OpenCode login in place: it is never copied, and no test login is ever made. The step prints the connection ID, its state and the next command:

- `opencode auth login` when the login is missing;
- the `chmod` when the directory is not private;
- `refresh-catalog` (`scripts/cortex-owner-tools.sh refresh-catalog [--workspace PROJECT]`) when the connection is ready.

`scripts/cortex-owner-tools.sh status` also reports a found OpenCode binary under `discovered_engines.opencode`, marked `optional` and `qualified`.

The catalog fills the way it does for the other engines:

- on each session open, from the `configOptions` OpenCode reports;
- on demand, with `refresh-catalog`, which starts a prompt-free `opencode serve` inside the catalogue jail and reads its v2 API (see above); no session, prompt or model switch is involved.

Efforts are read per model, because OpenCode offers different effort values per model and none at all for some.

OpenCode observations must also offer `cortex` in the `mode` selector before
either refresh or session capture saves a snapshot. Otherwise refresh reports
`opencode_cortex_mode_not_advertised` and leaves the previous snapshot untouched;
session capture likewise keeps the prior catalog. An advertised model list alone
does not establish usable Cortex routes.

Registering the connection is not enough by itself: OpenCode contributes no models to the selector until its catalog holds at least one successful refresh (there is no seed for it, unlike the built-in engines). A `configured` connection with no catalog snapshot yet is exactly as invisible in the model selector as an `invalid` one. After a `configured` state, run `refresh-catalog` (above), press **Refresh model lists** under Settings > Models, or open a new Cortex session, which also triggers a background refresh. Even with a catalog, every OpenCode model stays off until the owner switches it on under Settings > Models (routing `enabled`, see [configuration](../../configuration.md#routing-rules)); only switched-on models reach the selector, pins and automatic routing.

## What Cortex configures

Cortex builds OpenCode's whole configuration itself. It passes that configuration in `OPENCODE_CONFIG_CONTENT` (see `build_opencode_config`):

- **One agent, `cortex`.** It is configured as the default and only agent: `build`, `plan` and the `title` helper are disabled. OpenCode exposes agents as its `mode` option, so the Cortex mode floor for both coordinator and worker is `cortex`.
- **Built-in agent plugins removed.** `plugin` holds only removals: `-opencode.agent` and `-opencode.plan`. Those built-in plugins create `build`, `plan` and OpenCode's helper agents (`general`, `explore`, `compaction`, `title`, `summary`). No plugin is loaded. See [native logins](#native-logins-and-the-2020-catalog-snapshot) for why.
- **Permissions.** Deny by default, like a Claude or Codex session (see [OpenCode parity](../permissions-and-containment/index.md#opencode-parity)): the native `glob`, `grep`, `webfetch` and `websearch` tools (no Cortex equivalent) and `external_directory` ask, so each becomes an ACP `session/request_permission` that Cortex's permission bridge answers by path; `cortex_*` and the attached external servers' tools are allowed (the gateway re-checks each call); `read`, `edit`, `write`, `patch`, `shell`, `opencode_*` and every other tool are not offered: reads, writes and commands go through the gateway's `project_read`, `project_write`/`project_edit` and `command_run` (observed on 2.4.5: the model's tool list is `execute`, `glob`, `grep`, `webfetch`, `websearch`, and `tools.cortex.project_write(...)` inside `execute` reaches the MCP server). `task` (its `subagent` tool), `question` and `skill` are denied, which removes those tools.
- **Your providers, nothing else of yours.** `autoupdate` is off and `share` is disabled. No model or MCP server is configured. Provider definitions come from your configuration; OpenCode reads your native logins itself (below). The model is set per session through `session/set_config_option`, confirm-or-fail. MCP servers are passed only on `session/new`.
- **Both provider tables.** The catalogue imports the owner's `provider` table (1.x style, `npm` package) and OpenCode 2.x's own `providers` table (`package`, `settings`, `env`, per-model `limit` and `capabilities`). A `providers` entry must name a first-party `@opencode/ai/providers/` package; anything else is skipped as `package_not_allowed`. A provider defined in both tables is imported once.

OpenCode also reads your `~/.config/opencode` and the project's `opencode.json`/`.opencode/`. The jail hides the first behind an empty private tmpfs. `OPENCODE_DISABLE_PROJECT_CONFIG=1` turns off the second. `OPENCODE_DISABLE_AUTOUPDATE=1` is always set.

A custom provider (for example an OpenAI-compatible endpoint with its own `baseURL` and model list) is defined only in that hidden directory, so Cortex carries it over itself (`owner_provider_config`):

- **What is taken.** Exactly the `provider` definitions and the `enabled_providers`/`disabled_providers` lists of `config.json`, `opencode.json` and `opencode.jsonc` (JSONC allowed), merged in that order as OpenCode does. No agent, permission, MCP server, plugin, command or instruction. A provider Cortex itself names wins.
- **What is left out.** A provider whose `npm` package is not an `@ai-sdk/` package (that would be code loaded on your behalf), one with an unreadable `{file:…}` reference or a substitution that cannot be resolved, and everything once the imported part exceeds 64 KiB.
- **Credentials and substitutions.** Any API-key, token, secret, password, authorization or cookie field and every `headers` value is never put in the environment. Cortex resolves `{env:NAME}` from its own environment and `{file:path}` (`~/`, absolute, or relative to that directory), mounts each expanded string read-only from memory into the jail and names it `{file:<path>}`, exactly like the role prompt. This applies regardless of field name, including `accessKeyId`, `privateKey`, nested values and public fields such as `baseURL`. Empty credential or substituted values are dropped. Unknown literal fields cannot be classified as credentials; use substitutions for provider-specific credential fields.
- **Observable.** The engine observation `opencode_owner_providers` lists imported provider names (`imported`) and skip reasons, never values.

### Native logins and the 2.0.20 catalog snapshot

OpenCode opens the owner's existing `opencode.db` in its normal data directory
(`~/.local/share/opencode`). Cortex does not read credential rows, extract keys,
copy logins, change the data directory or set `OPENCODE_DB`. Native OpenCode
session state and logins share that database. Configured provider definitions
still use the containment import above; arbitrary owner agents, MCP and plugins
are not loaded.

The former alternate-database workaround was removed at the owner's request.
If an earlier build created `~/.local/share/opencode/cortex-opencode.db` (and
`-wal`/`-shm`), those files are no longer used. Cortex does not remove them; they
may contain previous Cortex/OpenCode session history.

`opencode acp` 2.0.20 is a thin client of a private `opencode serve` child. It
builds each directory's `session/new` catalog once, as soon as the server lists
any enabled model and any primary agent, and memoizes it for the process. Later
`session/set_mode`, `session/set_config_option`, `session/new` and
`session/load` validate against that same snapshot. A native login makes its
provider's models exist when the directory boots. Configuration (the `cortex`
agent, custom providers) is applied by OpenCode's own configuration plugins
about 150-200 ms later. The built-in `build` agent used to exist at once, so the
snapshot held `build`/`plan` and only logged-in providers.

Cortex therefore removes the two built-in plugins that create `build` and `plan`
(`plugin: ["-opencode.agent", "-opencode.plan"]` in its own
`OPENCODE_CONFIG_CONTENT`). The server's plugin supervisor reads configured
plugin removals before it starts any plugin, so no built-in primary agent ever
exists. The ACP catalog waits (up to OpenCode's own 5 s) for the configured
`cortex` agent; by then the owner's configured providers have been applied too.
If `cortex` never appears, `session/new` fails and the catalog and mode guards
still refuse the observation; Cortex never runs as a built-in agent.

A merged configuration alone does not work. The owner's `opencode.jsonc` merged
with Cortex's agent and delivered through every channel at once (global
`opencode.jsonc`, `OPENCODE_CONFIG`, `OPENCODE_CONFIG_CONTENT`, a project
`opencode.json` and `.opencode/agent/cortex.md`) still produced `build`/`plan`
and no custom provider (3 of 3 prompt-free probes). All of those sources feed
the same configuration plugins, which settle after the login's models exist.

Removing `opencode.agent` also removes OpenCode's hidden `compaction` and
`summary` helper agents and its `general`/`explore` subagents (subagents are
already denied). A manual `/compact` turn still completes (qualification test).

Each process still gets a private disposable `XDG_STATE_HOME` for startup.
`XDG_DATA_HOME` stays the owner's own; no separate database is created.

## Role instructions

The tested OpenCode 2.0.19 ignores `session/new` `_meta.systemPrompt` and has no other per-session instruction channel. The role prompt is therefore the prompt of the `cortex` agent: `{file:<path>}` pointing at a file the jail mounts **read-only from memory** (`engine_jail(data_files=)`). The host keeps only an empty mount point, so no other process can change the prompt.

The prompt contains, in order:

1. the unified Cortex base prompt (unless `CORTEX_UNIFIED_BASE_PROMPT=0`);
2. a note on how MCP tools are reached in this engine;
3. the role instructions;
4. the project's `AGENTS.md`/`CLAUDE.md` (OpenCode stops loading them once project configuration is off);
5. the attached-MCP-servers note.

OpenCode then appends its own environment block and tool catalog. Cortex uses this delivery channel for every `2.x.x` release; 1.x, 3.x and malformed versions resolve to UNSUPPORTED and are refused at launch. The instruction ledger records the prompt as `opencodeAgentPrompt`.

## MCP: the Cortex gateway through Code Mode

In the tested 2.0.19 build, a session's MCP servers are **not** separate model tools. They are reached only inside OpenCode's `execute` (Code Mode) tool as `tools.<server>.<tool>(input)`, for example `tools.cortex.read_report(...)`.

`execute` is therefore kept enabled. Observed behaviour:

OpenCode workers discover Cortex tools with `search` and call them through
`tools.cortex`. The one-shot permission check reads the whole program,
including local result bindings and explicit calls inside `Promise.all`.
The receiving gateway checks the role, stage and arguments for each dispatch.

- **Permission requests.** Calls of `cortex_*` and the attached servers' tools raise none: the configuration allows them and every Cortex MCP call is re-checked by the channel-bound gateway. A script's own `fetch` raises one request (kind `other`, title `execute`, `rawInput.code`), decided as a declared native command.
- **Catalog.** Code Mode's catalog holds the session's MCP servers, `opencode` (session move/rename, model search, MCP resources) and `browser` (fails without OpenCode's desktop app). It has no shell or file tools, and `fetch` is available.
- **Timing.** OpenCode connects its MCP servers during session startup. After `session/new`, Cortex waits for the broker to record a complete tool list before sending the first prompt. The wait uses the configured session deadline capped at two seconds. If discovery remains incomplete, the runtime reports `opencode_mcp_not_ready`. The receipt records the broker’s response. The subsequent worker call establishes that the engine can actually use the tool.
- **Tool cards.** OpenCode reports each Code Mode call as the wrapper itself: title `execute`, kind `other`, `rawInput.code`, and at completion `rawOutput.metadata.toolCalls` plus the returned text only in ACP `content`. Before any presenter sees it, Cortex rewrites it into the MCP card format Codex uses:
  - The title becomes `mcp.<server>.<tool>` (for example `mcp.cortex.read_report`). While the call runs, the name comes from the first `tools.<server>.<tool>(` in the code; that is a hint only, and the completed call list replaces it. A top-level helper such as `search` keeps its own name. A call whose inner tool is not known yet is titled `Code Mode`, never `execute`, which presenters would take for a shell. With several inner calls, the card is named after the first MCP call; all calls stay in `rawOutput.metadata.toolCalls`.
  - `rawInput` becomes `{server, tool, arguments, code}`. The original JavaScript is kept in `code`.
  - The returned text is also placed in `rawOutput.result.content`, next to OpenCode's own `metadata`.
  - A completed call whose inner call reports `status: "error"`, or whose `metadata.error` is `true`, is shown as `failed`, with that text as `rawOutput.error`. An engine-reported `failed` wrapper also puts its returned text in `rawOutput.error`. Terminal updates repeat the resolved title so the durable completion observation keeps the MCP name rather than the initial `Code Mode` title.

Updates recorded before this change remain unchanged in the journal. An inner error changes a completed card to failed; engine-reported failures remain failed. Native shell inputs and Codex/Claude MCP cards are unchanged.

  A title-only pending snapshot is ambiguous after the bridge drops the kind;
  it keeps the existing presentation until code or inner calls arrive, rather
  than guessing and relabeling native shells.

Therefore old cards whose returned text existed only in `content` cannot display that text through this fallback. They show the truthful label, arguments and status, with no invented output; execution metadata alone is not displayed as a result. If a result already exists in `rawOutput.result`, it uses the normal MCP output path. A failed replay card uses available error/result text, otherwise a generic failure label. No stored session or task evidence is rewritten.

## Process isolation (control-server credential)

Each `opencode acp` starts a private `opencode serve` child on `127.0.0.1` and keeps its Basic-auth password in its environment. The OpenCode jail runs in its own user, PID and IPC namespaces (`engine_jail(isolate_processes=True)`).

- The Rust catalogue launch runs in its own Landlock domain. Another confined process (`command_run`, a contained MCP server, another catalogue read) is in a sibling domain, and Landlock refuses it ptrace-mode access to the OpenCode processes, including `/proc/<pid>/environ`. (The bullets above about the jail's namespaces describe the former Python engine jail.)
- Processes in the parent user namespace can still read it. That means the Cortex runtime itself and your own shell, both already inside your trust boundary.
- Cortex never reads, uses or relays the password.
- Inside its own jail, the model's shell could reach its own control server, but that grants nothing its shell cannot already do in that jail.

## Launch and version checks

OpenCode is launched only:

- from a verified install (`opencode_install_unverified`);
- inside the engine jail (`opencode_requires_engine_jail`);
- when the running engine's `initialize` `agentInfo.version` is qualified (`opencode_version_unqualified`, also on catalog refresh).

The data directory's `bin` (helper executables OpenCode downloads and later runs in your own sessions) is read-only in the jail. Pinned dependencies are not involved: OpenCode is a standalone binary with its own updater, which Cortex turns off for its processes.

## Permissions and deletion

Native tool requests reach the same permission bridge as the other engines:

- Shell commands arrive as `kind: execute` with `rawInput.command`, so a declared `rm` is recognised lexically and asks you in Guarded mode, exactly as for Codex.
- Code Mode cannot call shell or file tools. A deletion through Cortex's own `project_delete` asks you inside the gateway.
- When a permission is refused, OpenCode ends the **whole turn** with `stopReason: cancelled`, where the other engines only fail that one tool call. Cortex records its own refusal. The turn then continues in the same session with a runtime notice that the call was refused, at most three times per prompt. A user cancellation is never continued.

## Options, routing and access mode

- **Options.** `model` is always set, since OpenCode's own default is a free OpenCode Zen model. `effort` is set when the route carries one; it is pre-checked only when the route's model is already current, otherwise `configure()` re-checks it after the model switch. `mode` is always `cortex`.
- **Routing.** By default every `opencode` route is excluded from automatic selection. A `routing.json` `models.opencode.auto` list makes exactly the listed models eligible (with `models.opencode.tiers` and `policy` placing them; unlisted OpenCode models get a tier by list position), and an exact `auto_allow` entry lifts the exclusion for one route; the model selector or a `pin` runs any offered route. Model IDs contain the provider, so an entry names both (`models.opencode.auto: ["anthropic/claude-sonnet-4-5"]`, or `"opencode/anthropic/claude-sonnet-4-5"` in `auto_allow`). A plan node hint may name an exact OpenCode route (`opencode/anthropic/claude-sonnet-4-5`) copied from `list_route_options`; it is honoured only when that route is eligible for automatic routing, and an engine-level `opencode` hint does not lift the exclusion. See [owner-configured models](../routing-and-fallback/index.md#owner-configured-models-selection-tiers-and-policy).
- **Access modes.** Guarded and Auto both work at the bridge. OpenCode has no more permissive mode to switch to, so Auto only answers the permission cards.

## Recovery, compaction and usage

- **Recovery.** Cortex never calls `session/load`, `resume`, `fork`, `close` or `delete` on an outgoing engine. Recovery opens a fresh session and process.
- **Compaction.** OpenCode documents `/compact`, but no compaction signal was observed over ACP. The tier is `controlled_boundary`: Cortex refreshes context only at its own boundaries. A manual `/compact` completes without OpenCode's removed `compaction` helper agent.
- **Usage.** Cortex records genuine `usage_update` (`used`, `size`, `cost`) and prompt-result `usage` when reported. The inspected OpenCode 2.2.0 ACP adapter reports context only at prompt/turn end, not after each model step; its provider-error path skips that final context update and normal token-bearing response. Worker cards without a context snapshot explicitly explain the turn-end reporting and possible error-path loss, even when token totals exist. A genuine snapshot replaces the explanation with the normal Context meter; no occupancy or window size is inferred from cumulative tokens. OpenCode provider plan usage is not reported to Cortex: the route-selection line explicitly says unknown and directs the owner to the provider's account usage page. Any displayed plan percentage is a snapshot at route selection, not a live meter.

## Can all current Cortex functionality work through OpenCode v2?

The table records the no-paid qualification observations.

| Area | No-paid evidence on 2.0.19 (not a guarantee for every 2.x release) |
| --- | --- |
| Runtime-owned lifecycle, plans, review, verification | Engine-independent; works |
| Jail scopes, out-of-scope write refusal | Works (qualification test) |
| Cortex MCP gateway | Works through Code Mode `execute`, after the MCP settle wait |
| External MCP servers from the client/registry | Passed on `session/new` like the others; not separately exercised |
| Role instructions, project rules | Launch-time agent prompt; works |
| Model / effort / mode confirm-or-fail | Works; efforts are per model |
| Native subagent ban | Tool removed by configuration |
| Guarded deletion confirmation | Works for declared shell `rm` |
| Usage, cancellation | Earlier qualification passed; inspected 2.2.0 reports context only at turn end and skips it on provider error (see Usage above) |
| Recovery | Fresh session (the same as the other engines) |
| Compaction signal | Not observable; controlled boundary only |
| Plan-window quota | Not reported to Cortex; UI explicitly shows unknown and a provider-account usage hint |
| Structured auth/quota failure classification | Not observed; such failures surface as ordinary engine errors |
| Owner's custom providers and native logins | Works on installed 2.0.20 with the native `opencode.db` once the built-in agent plugins are removed (qualification test and owner-account catalog refresh); no alternate database |
| OpenCode desktop browser tools | Unavailable in ACP |

## Custom providers with context limits and modalities (Nexum example)

OpenCode applies its own defaults to a model the owner's configuration does not describe: context 200,000, output 32,000, tools on, input text and image. These are defaults, not provider facts. Put the provider's published values in the model entry (`providers.<id>.models.<model>.limit`/`capabilities` for 2.x, `provider.<id>.models.<model>.limit`/`modalities` for the 1.x table; keep both while Cortex's catalogue still reads the 1.x table). Take them from the provider's own `GET <baseURL>/models` and documentation; where neither publishes a value, observe it (a one-image prompt per model) or leave it unset rather than guessing.

For the Nexum Router (`https://dialagram.me/router/v1`, one flat plan, no Cortex-side usage meter) on 2026-12-06: its `/models` publishes `context_window`, `context_length` and `max_input_tokens`, all 200,000, for each of its 13 models, and no output limit or modality. A one-image prompt (left half blue, right half yellow) through `opencode acp` was answered correctly by the 12 named models and refused by `nexum-router`, the router alias, which answered that it saw no image. The provider's guide also states a 200,000-token window; an earlier hand-written 1,000,000 / 384,000 for `deepseek-v4.1-flash` contradicted both. The owner's configuration now carries `limit.context` 200,000 for all 13, input `text`/`image` for the 12 and `text` only for `nexum-router`. The 32,000 output limit is OpenCode's default, written out because the schema requires it.

## Evidence and limits

- The former Python suite `test_engine_opencode` (default suite, no binary needed) covered these paths (removed on 2026-11-16, not ported):
  - registration and qualification tables;
  - configuration content and prompt assembly;
  - option mapping;
  - environment pins (every `OPENCODE_DB` override is refused) and native `XDG_DATA_HOME`;
  - owner provider definitions as jail files, no database credential extraction, and a jailed launch using the native database;
  - install trust, sandboxed version probe and onboarding states;
  - launch refusals;
  - jail isolation, masking and the read-only prompt file;
  - sibling-jail `/proc/<pid>/environ` denial;
  - automatic-routing exclusion and refusal continuation.
- The former Python qualification test ran the real binary through `EngineSessionManager`, the engine jail, the brokered Cortex MCP server and the permission bridge. It uses a loopback fake OpenAI-compatible provider, which is the only test seam: it is added to Cortex's configuration. The disposable owner configuration also defines a provider on the same endpoint with a stand-in key: it must be offered, a turn on it must authenticate with that key read from its jail file, and no OpenCode process environment may hold the key. The disposable data directory is created by the binary itself (one prompt-free `session/new`, which fetches the public models.dev catalog) and holds stand-in logins for `nvidia` and for a third owner-configured provider: `session/new` must still offer only `cortex`, list `nvidia` models, and a turn on the third provider must authenticate with its login; native credential rows must stay unchanged while session state uses the same database. Opt in with `CORTEX_PINNED_OPENCODE_BINARY=<absolute path>`.
- On 2026-09-29, against 2.0.19, the qualification test failed once and then passed 10 consecutive runs. The failed run was the first after the MCP settle wait was added: the test provider's model was missing from `session/new`'s options. Twelve raw ACP launches outside the jail did not reproduce it, and the cause was not isolated. In production, a route model that is not offered fails configuration closed.
- On 2026-09-30, the same no-paid installed-binary qualification passed against OpenCode 2.0.20 with a loopback fake provider. This does not establish the owner's BytePlus model in ACP or a live user-route outcome.
- **Native-login qualification passes on 2.0.20** (2026-09-30):
  the former Python qualification test passed (6 consecutive runs),
  including a manual `/compact` turn. With the plugin removal switched off, it
  fails with `['build', 'plan'] == ['cortex']` before any prompt.
- Prompt-free probes with a stand-in `nvidia` login: without the removal, 2 of 2
  offered `build`/`plan` and only `nvidia`. With it, 26 of 26 offered only
  `cortex` together with `nvidia`, `opencode` and both configured custom providers
  (one keyed only by a database login). On a directly launched `opencode serve`,
  the `cortex` agent appeared about 150-170 ms after start and the custom
  providers about 25 ms later. This ordering is not an OpenCode guarantee. A
  catalog that ever misses a configured provider only fails that route closed
  (`opencode_acp_option_not_offered:model`) until the next refresh.
- Earlier failed probes (a delayed `session/set_mode`/`session/set_config_option`,
  another `session/new` or `session/load`, a standard global config or agent
  file, a different cwd spelling) all hit the memoized catalog. `opencode acp`
  has no `--agent`, attach or server option: it always spawns its own
  `serve --stdio --port 0` child.
- **Fresh owner-account dev refresh, native database** (2026-09-30): catalog snapshots `cs_01fd91b8145a` and `cs_3199ac0a6401`, 148 routes each, every route in mode `cortex`: `byteplus-plan` 10 (including `glm-5.3-flash`), `minimax-coding-plan` 8, `moonshotai` 4, `nvidia` 57, `opencode` 40, `opencode-go` 29. No new database file appeared and the credential-row metadata was unchanged. The earlier failing refresh (build/plan) counted 79 `opencode` models; that snapshot predates OpenCode's account configuration, which is fetched for a native `opencode` login and applied with the other plugins.
- Cortex now permits every OpenCode 2.x patch/minor release without a per-release behavior test. This relaxes **release-specific compatibility qualification**, not binary path trust, sandboxed version probing, jail/process isolation, permission-bridge policy or launch-time `agentInfo.version` major checking. The 2.0.19 behavior observations above may differ on a later 2.x release; a session still fails closed when a requested model, effort or mode is not offered or confirmed by its ACP options.

`opencode models` is not Cortex's route catalog. Cortex derives offered routes from an onboarded connection's prompt-free ACP `session/new` `configOptions`, then applies the owner's `models.opencode` selection. A missing model in that host catalogue does not prove a Cortex route is missing; nor does a CLI-only `opencode models` listing prove ACP can select it. Refresh a configured connection and inspect its `route_catalog` before claiming the exact route is usable.

## How a Code Mode step reads in the Workspace feed

OpenCode sends a single `execute` step for a script. In the webview,
the conversation and worker activity show each available call and target
before you open the shared script details. The outcome belongs to the
script. A successful script can skip a conditional call.

- **Project reads.** The gateway records successful `project_read` targets
  separately, including paths the script computed at runtime. Successful
  inline reads in a batch appear once per distinct safe path, even if a
  different member failed. Failed, deferred, missing or unsafe targets yield
  no read row. OpenCode supplies no shared identifier linking a read to a
  script, so Cortex keeps these rows separate and omits duplicate
  `project_read` hints from new scripts.
- **Other calls.** The [history projection](../../../crates/cortex-core/src/projections/code_mode.rs)
  links commands, report reads, writes and edits recorded on the worker’s
  channel during the step. The webview marks hints from script text alone
  **Unconfirmed**. Older scripts can still contain read hints. A read with
  no identified path shows **Path unavailable**. Only an explicit `.` or
  `./` identifies the project root.

Activity totals count linked operations and separately recorded reads.
A script with no listed calls stays visible as **Ran a script**. The script
itself adds no extra shell command or nested operation.

# Cortex Workspace (minimal) — Architecture

Minimal Rust rewrite of `/mnt/nvme2tb/Web_Projects/cortex-orch-acp` (the "source project").
Desktop only. Rust backend + Rust (Slint) frontend. DDD layering, TDD (tests written first,
`cargo test --workspace` must pass). No SQLite: all state is files, Claude-Code style.

## Principles
- **Coordinator decides strategy, runtime enforces facts.** The coordinator model plans and
  delegates ONLY through MCP tools (`plan_submit`, ...). Models never mutate state directly:
  native Bash/Edit/Write/Agent tools are disabled; all project access goes through `cortex` MCP tools.
- Worker organization is preserved from the source: 5 worker profiles
  (`general` write, `explorer` read-only, `code_reviewer`, `build_verification`, `senior_consultant`)
  + 16 competency modules, composed instructions, report templates, skills read via `read_skill`.
- Tool names and input schemas are preserved from the source (`resources/tools.json`,
  trimmed: no sprint tools, only the 5 canonical profiles). Only tools that are implemented are
  advertised in `tools/list`.
- Settings files are kept **in their original format** (no schema simplification).
- No sprints, no Android, no remote, no worktrees, no sandbox, no migrations.

## DDD / TDD rules (mandatory, owner requirement)
- **TDD:** every behavior starts with a failing test. No production code without a test that
  drives it. Bugs are fixed by first adding a reproducing test.
- **Domain layer** (`cortex-domain`): bounded-context modules (`project`, `task`, `planning`,
  `routing`, `settings`, `profiles`). Aggregates guard invariants in their methods; value
  objects validate in constructors; no public fields that bypass invariants; aggregate
  methods emit domain events; domain services are pure; repository ports are traits here.
  No IO, no async runtime.
- **Application layer** (`cortex-app`): use cases / application services orchestrate domain +
  ports; no business rules that belong to aggregates; tested with in-memory port fakes.
- **Infrastructure** (`cortex-store`, `cortex-acp`, `cortex-mcp`): adapters only; repository
  adapters pass a shared contract test suite (also run against in-memory fakes).
- **Presentation** (`cortex-desktop`): no business logic; talks to the application layer through
  a port; view-model mapping is pure and unit-tested.

## Crates (dependency direction: top depends on bottom)

```
apps/cortex-desktop   Slint UI (Rust). Runs the orchestrator in-process. Also handles `mcp` argv.
crates/cortex-app     Application layer: use cases, orchestrator runtime, instruction composer,
                      engine sessions (via an `AgentRuntime` port, ACP adapter), settings import.
crates/cortex-tools   Application layer behind the MCP channel: channel auth, tool use cases
                      (implements cortex-mcp::ToolHandler), `run_mcp_from_env()` entry.
crates/cortex-store   Infrastructure: file repositories implementing domain ports.
crates/cortex-acp     Infrastructure: outgoing ACP client (spawn engine, JSON-RPC NDJSON) + `fake-engine` bin.
crates/cortex-mcp     Infrastructure: MCP stdio server (protocol, catalogue, schema validation),
                      generic over a `ToolHandler` trait. No domain knowledge.
crates/cortex-domain  Pure domain: entities, value objects, state machine, plan validation,
                      routing resolver, ports (traits). No IO, no tokio.
```

## Data home (file database)
`CORTEX_HOME` env, default `$XDG_CONFIG_HOME/cortex-workspace/` (i.e. `~/.config/cortex-workspace/`).

```
~/.config/cortex-workspace/
  config/                       # original format; seeded on first run from resources/config-defaults (Claude + Codex preset)
    routing.json                # active routing (original schema)
    routing-profiles.json       # presets (balance/default/economy/infinity/quality)
    defaults.json               # coordinator default, language, ceiling
    connections.json            # engine launch commands + credential dirs
    auxiliary-models.json
    model-availability.json
    mcp-servers.json
  resources/                    # optional user overrides of bundled ./resources (agents, skills, ...)
  projects/<slug>-<hash8>/
    project.json                # {id, name, root, created_at}
    tasks/<task_id>/
      task.json                 # Task aggregate (state, revision, goal, plan, answer, synthesis, options...)
      nodes/<node_id>.json      # plan node / assignment: role, objective, deps, scope, status, result, route, attempts
      events.jsonl              # append-only domain events
      inbox.jsonl               # owner messages / answers not yet delivered to coordinator
      questions/<qid>.json      # pending questions (owner-facing)
      reports/<report_id>.md    # published reports (+ reports/index.json)
      drafts/<draft_id>.md
      requests/<actor>/<request_key>.json   # tool idempotency receipts
      channels/<channel_id>.json            # MCP channel identity (secret sha256, role, profile, stage, node, revoked)
      sessions/<session_id>.jsonl           # ACP transcript: user prompt, session/update stream
      commands/<ref>.json                   # command_run outputs
  lock files: `<dir>/.lock` via flock; every JSON write is write-temp + fsync + rename.
```
IDs: `p_<uuidv7-simple>`, `t_<...>`, `n_<plan id>`, `r_<...>`, `ch_<12hex>`.

## Domain model (cortex-domain)
- `Project { id, name, root: PathBuf, created_at }`
- `Task { id, project_id, title, goal, state: TaskState, revision: u32, plan: Option<Plan>,
   answer: Option<String>, synthesis: Option<Synthesis>, review_cycle: u32, replans: u32,
   failure: Option<String>, options: TaskOptions, created_at, updated_at }`
- `TaskState`: `Draft, Planning, Executing, Reviewing, Verifying, Reconciling, WaitingUser,
   Completed, Failed, Cancelled, Paused`. Transitions are methods on `Task` returning
   `Result<DomainEvent, DomainError>`; illegal transitions are errors (unit-tested table).
- `Plan` (from `plan_submit.plan`): `outcomes[]`, `tasks[] -> PlanNode {id, role(explorer|general),
   objective, dependencies, scope, competencies, model(tier), complexity, read_only, priority, work_kind}`,
   `verification: Vec<Vec<String>>`, `deliverable`, `max_parallel_workers`.
   `Plan::validate()` — unique ids, known deps, acyclic, valid competencies/roles.
- `Node { plan node + status: Pending|Running|Completed|Failed, attempts, route, result: Option<WorkerResult> }`
- `WorkerResult { summary, report, checks[], objective_status, verdict?, findings? }`
- Scheduler (pure): `ready_nodes(nodes, running, max_parallel)` — deps completed, priority order,
   no overlapping write scope with running writers.
- `Question { id, from (coordinator|node), text, options, recommended, answer }`
- `DomainEvent` enum (serialized to events.jsonl).
- Settings (typed views over the ORIGINAL json, unknown fields preserved via `#[serde(flatten)] extra`):
  `Routing`, `RoutingProfiles`, `Defaults`, `Connections`.
- `RouteResolver` (pure): input = routing + connections + request
  `{role/profile, work_kind, tier, complexity, avoid_routes}` → `Route {engine, model, effort}`.
  Semantics (compatible subset of the source): candidates = engine.auto order, ∩ enabled, not
  matched by `deny` globs, engine ∈ providers and has a connection; must be placed in the requested
  tier (`models.<engine>.tiers`); prefer models whose `policy.preferred_for` contains the work kind;
  effort = `tier_efforts[tier].min` (complexity high → `.max`), clamped to `[effort_floor, max_effort]`.
  Coordinator route = `defaults.defaults.coordinator`, fallback first usable `coordinator_models`.
  `request_names` in the task goal pin the model.
- Ports: `ProjectRepo`, `TaskRepo`, `NodeRepo`, `EventLog`, `ReportStore`, `QuestionRepo`,
  `ChannelRepo`, `RequestReceipts`, `TranscriptLog`, `SettingsRepo` (traits; cortex-store implements).

## Orchestration (cortex-app::orchestrator)
Modules by phase: `mod.rs` (driver loop, config, cancel), `sessions`, `planning`, `execution`, `review`,
`verification`, `reconciliation`. Plan nodes are created ONLY by the `plan_submit` tool through the domain
service `planning::reconcile_nodes` (first plan / replan / supersede; reserved review/repair nodes untouched);
the orchestrator only reads them (a plan without nodes fails the task). Reserved node ids and the active
node set are domain rules (`Node::review_id/repair_id`, `active_nodes`). `App::subscribe` callbacks are
coalesced (leading + trailing, 150 ms). End-to-end tests: `crates/cortex-app/tests/e2e.rs` (real store,
ACP runtime, `fake-engine`, `cortex-tools-mcp`).
Per task, one async driver (tokio):
1. **Planning** — launch coordinator ACP session (profile `orchestrator`, route = coordinator).
   Prompt = goal + language directive + pending inbox. After the turn ends, read task:
   plan accepted → Executing; `answer_submit` → Completed (answer); question → WaitingUser;
   nothing → one nudge turn, then Failed.
2. **Executing** — `ready_nodes` → spawn worker sessions (profile `worker-<role>`, competencies
   appended, brief = JSON assignment brief). Turn end: node must have `result_submit`; otherwise one
   retry on a different route, then node Failed. `ask_question` from worker → owner question (WaitingUser for that node).
3. **Reviewing** — reserved `worker-code-reviewer`, stage `review`, route must differ from authors'.
   APPROVE → Verifying; REQUEST_CHANGES/BLOCK → repair `general` nodes (max 2 cycles).
4. **Verifying** — runtime runs `plan.verification` argv in project root (no shell), records checks.
   Failure → coordinator turn to fix (`verification_submit`/`replan_request`) max 2, else continue with not_verified.
5. **Reconciling** — coordinator turn: call `synthesis_submit` → Completed.
Owner follow-up message on a finished task → revision+1, back to Planning with context.
Coordinator session is kept alive across its turns while the app runs.

## MCP channel (tools transport)
Engine gets `mcpServers: [{name:"cortex", command:<current exe>, args:["mcp"],
env:[CORTEX_HOME, CORTEX_PROJECT_DIR, CORTEX_TASK_ID, CORTEX_CHANNEL_ID, CORTEX_CHANNEL_SECRET]}]`.
The `mcp` process authenticates the channel from `channels/<id>.json` (sha256 of secret, not revoked),
picks the catalogue by `role|profile|stage`, validates args against the schema, enforces
`request_key` idempotency, and executes handlers directly against the file store (with flock).
The orchestrator observes results by re-reading the store after each turn.

## ACP (cortex-acp)
NDJSON JSON-RPC 2.0 over child stdio, hand-written (as in source `crates/cortex-engine/src/engine.rs`).
`initialize {protocolVersion:1}`, `session/new {cwd, mcpServers, _meta}`, `session/prompt`,
`session/update` (streamed to caller), `session/request_permission` (allow `mcp__cortex__*` /
cortex tools only, reject others), `session/cancel`, `session/set_config_option` (model/effort).
Claude: `_meta.claudeCode.options` with `systemPrompt`, `disallowedTools`, `strictMcpConfig`, etc.
Codex: env `CODEX_CONFIG` + `model_instructions_file`. Launch argv/env from `connections.json`.

## UI (apps/cortex-desktop, Slint 1.19.1)
Design system copied from source `crates/workspace-slint-ui/ui/tokens.slint` (dark/light warm palette,
accent #e0915f, Inter + JetBrains Mono). Screens: sidebar (projects tree + tasks), project page
(task list + "New task"), new project dialog (name + folder path), task conversation
(goal, coordinator messages, worker rows with status, plan, questions with answer box, result/synthesis,
composer for follow-up). Settings UI is out of scope.

# Cortex repository development

The product is Rust and contains no Python. Use the pinned Rust toolchain (`rust-toolchain.toml`) through `~/.cargo/bin/cargo` and run builds and tests under `umask 022`. Runtime behavior belongs entirely below `./`.
Do not activate orchestration merely because this repository is named Cortex;
only an explicit user selection activates the bundled orchestrator skill.

Cortex is the Cortex Workspace: the native desktop and Android apps over the
local `workspace-service` runtime (the shipped Release package contains only
`cortex-workspace` and `cortex-workspace-service`). Cortex is not an ACP agent
and has no incoming ACP entry; it talks to the engine adapters
(`claude-agent-acp`, `codex-acp`, OpenCode) over outgoing ACP. See
`docs/project/architecture.md` for the full section map.
The Codex-plugin/gateway harness (the MITM gateway, the pinned-dependency
installer, native Codex profile registration, the lifecycle hook dispatcher, the
Codex-native `_meta` adapter, and the `.codex-plugin/` manifest) is not part of
the product. `SECURITY.md`'s "Current Workspace service boundary" describes the current security model.
Treat `docs/project/index.md`, `docs/features/index.md` and `SECURITY.md` as the current product references.
Documentation never references tasks, assignments or task reports.

The coordinator owns task strategy: it proposes the plan, priorities, worker
roles, recovery choices and fixes, and decides when another model turn is needed.
Workers resolve problems within their assignments and declared authority. The
runtime executes and enforces the coordinator's authorized choices, retaining
control of lifecycle state, graph and dependency validity, resource and write
conflicts, routes, permissions, process settlement, evidence binding, required
independent review, verification and completion. It may refuse an unsafe or
invalid choice and report the observed obstacle; it must not silently substitute
its own work strategy. No model may directly execute, delegate, mutate runtime
state or bypass these runtime checks: model-originated decisions and mutations
must use the dispatched, channel-verified tools. Fast retains the current
independent-review obligation when review is required. Keep tool argument
contracts in advertised schemas and property descriptions, never in skills or
profile instructions. One narrow exception: the `codex-acp` tool cheat sheet
(`compose` in `crates/workspace-service/src/native_instructions.rs`) may restate required
and optional fields, enum values, array item fields, schema-derived numeric/length
bounds and an example call, because it is rendered mechanically from the live
channel tool schemas (`schema::catalogue` in `crates/cortex-engine/src/schema.rs`) at session start and appended only to `codex-acp`
sessions, whose code mode lists nested tools by name and description only. It
is derived output, not authored prose: never hand-edit contract text into it,
and it does not reintroduce model-driven delegation. Generate only the five canonical worker
profiles. Compose worker instructions from a base and the selected competency
modules. Retained roles keep their original access classes, routing and shared
report protocol. Do not reintroduce model-driven delegation,
acceptance or compatibility routes. Model-originated mutations require dispatched,
channel-verified MCP tools/call; runtime-owned state transitions and events commit
transactionally. Release readiness is decided only by the checks listed in
`docs/project/verification.md`; do not treat a checkout as releasable without them.

New start and resume paths bind their own input to its task, attempt and turn,
then use the existing scheduling, continuation and completion decisions. Add a
separate decision only when the runtime must choose a different outcome. Before
repeating work, record which input or requirement changed and which prior result
that invalidated. Retain independent completed work and applicable review and
verification evidence. When command delivery is uncertain, reconcile its
recorded outcome before issuing another command.

Throughout design, implementation, qualification, and live work, use only
capabilities that are actually supported and observable in the currently installed
host and engine version. Before relying on a capability, verify that it exists in
that current host. Do not require hypothetical or future host APIs, typed contexts,
receipts, hooks, enforcement, models, tools, or transports. If a needed capability
is absent, redesign within current-host mechanisms or report the work genuinely
impossible; do not wait for or request a new host, synthesize evidence, claim a
host enforced a boundary it did not, or mark an attempt accepted without real
evidence. Tests and acceptance scenarios must themselves be executable today.

Tasks finish without self-made blockers. The runtime records host facts at
task start (GitHub CLI and native logins by exit code, passwordless or
password-needed sudo, free space, display, Docker, Git state) into the
coordinator's capsule; plan around them from the first turn instead of
discovering them late, and treat a gap as a fact to work around, not a stop.
Project rule files (`AGENTS.md`, `CLAUDE.md`, `CLAUDE.local.md`, `GEMINI.md`,
`.agents/`, `.claude/`, `docs/project/verification.md`) carry no default write
protection: when the work needs a rule-file change, the runtime approves it like
any other project file and the owner is not asked; only an explicit owner
`deny-write: <path>` protects one. Reuse built
packages; `build-deb` keeps only the newest two builds and caches per channel
(`scripts/cortex-xtask.sh clean-builds`), and `target/` is cleaned only with an
explicit `cargo clean`.

### Temporary files from builds and verification

The agent that starts a build, test or qualification run owns its cleanup,
including work delegated to subagents. Before creating a large worktree,
toolchain copy or compilation cache, check free space on the filesystem that
backs the scratch directory. Reuse compatible inputs and retire a superseded
run before creating its replacement.

Orchestration never writes to the system `/tmp` or `/var/tmp`. For every project the
runtime creates a private `.tmp` in the project folder, ignores it locally in
`.git/info/exclude`, and points `TMPDIR`, `TMP`, `TEMP` and tool-specific temp
variables of every command and session at a directory inside it. Scripts of this
repository source `scripts/project-tmp.sh` (`project_tmp`, `project_scratch`). This
repository's own test suites need a scratch outside every Git work tree (some assert
a folder in no repository; the store refuses tmpfs), so `outside_git_scratch` and
`cortex-xtask test-fast` use the caller's `TMPDIR` when it qualifies, otherwise
`CORTEX_TEST_SCRATCH`, `$XDG_CACHE_HOME/cortex-scratch` or `~/.cache/cortex-scratch`, and
otherwise keep the runtime's `.tmp` scratch. The owner-storage guards ignore a `.cortex` or
`.cortex-dev` marker at an ancestor when the path continues through that ancestor's
top-level `.tmp` or `.cache/cortex-scratch`
(`cortex_core::project_tmp::path_in_scratch_of`); never the system temp.
Do not create `.tmp` by hand.

For disposable build and verification worktrees on a configured build mount, launch the complete run through `scripts/with-build-storage.sh --worktree COMMAND [ARG ...]`. Write its report and handoff evidence under `$CORTEX_BUILD_EVIDENCE`. In an existing checkout, `scripts/with-build-storage.sh ~/.cargo/bin/cargo ...` selects the shared compiler cache. Use the normal Dev/Release package launchers for archive builds.

Give each run a private scratch directory and a separate private evidence
directory. Set up cleanup at launch for success, failure and interruption.
For detached jobs, bind cleanup to the job's lifetime. On restart, reconcile
abandoned directories against the recorded job identity. Preserve the report,
necessary diagnostic logs and any package needed for handoff or the next check.
Verify retained package hashes before releasing the scratch copy.

Once the last consumer finishes, remove that run's disposable worktrees,
extracted packages, copied tools, dependencies and build outputs, including
those under the project's `.tmp`. Check for remaining processes, mounts and
dependent runs before removal. Use exact owned paths and unregister temporary
Git worktrees with Git. Record the retained evidence path, reclaimed space
and any still-active directory with its cleanup owner. `clean-builds` handles
the package build tree; the launcher owns these additional directories.

## Native app design rule

The native Rust and Slint app (`crates/workspace-slint-ui` and the Slint desktop and
Android apps) is built as well as it can be for a native app, not as a literal copy of
the webview (`packages/workspace-ui`). The webview stays the reference for colours,
sizes and spacing, and parity is kept wherever it is right. When a different native
approach is better, do not adopt it silently: propose it to the owner through the
question route with the current webview behaviour, the proposal, the reason and the
consequences, and adopt it only after the owner explicitly approves. Document each
approved deviation as native-only in `docs/cortex-workspace/native-design-system.md`.
A proposal the owner has not decided stays a proposal and the webview behaviour applies.
This binds every later task that touches the native app.

## Qualification evidence discipline

Apply these rules to qualification evidence:

- Never invent, synthesize, or infer a passing result from an absent signal;
  an unsupported or unobservable signal is reported as such (`not_applicable`
  or a retained diagnostic), never silently treated as success.
- A hard failure, a pending/incomplete state, or mismatched/ambiguous/
  replayed/truncated evidence blocks acceptance; it is never downgraded to a
  diagnostic to let a run pass.
- Evidence must be complete and non-truncated, and must bind to one real,
  exact, non-replayed identity (task, session, artifact, or report) — no
  opaque or duplicated binding stands in for it.
- Report unrun or unverifiable checks explicitly rather than omitting them.
- No mutation, private-target access, or destructive action is ever excused
  by "it was only a diagnostic."


Use one real `pipeline.md` per task, newest edition first with older editions
below. Other reports are immutable real Markdown files. Each logical project
and channel has one private SQLite database and published Markdown tree under
the channel's XDG state root (default release `~/.local/state/cortex/projects/`).
Linked worktrees share that store. Workspace Dev has its own state root and
never reads, imports or migrates the release store. The project-side `.cortex`
and `.cortex-dev` directories retain a location marker for their channel.
Both the newest-first catalogue and report content use bounded cursor reads.
Workers select relevant reports. See [storage and recovery](docs/project/storage.md).


The current store format is 14: one durable private SQLite `cortex.sqlite3` per
project and channel holds the compact relational state, and the append-only
`history.index` beside it holds the conversation history rows (`host_transcript`,
`host_updates`, exposed as SQL views; `history_roots` holds the current root
locators). Index bytes are fsynced in the commit hook before SQLite commits the
new root. There is no disposable SQL projection, scratch copy or transaction-log
replay. When the Rust store (`crates/cortex-core`) opens a project-local
format-11 database with `Store::open(.., OpenMode::Initialize)`, it automatically
performs the verified format-11 to format-12 migration under the exclusive access
lock, retains a private backup in `.migration-backups/`, relocates eligible
legacy storage with a verified location marker, and converts the store to format
14 in one immediate transaction by moving the history rows into `history.index`
(a new store, created with the format-12 schema first, takes the same
conversion). An initializing open of a format-13 store finishes any pending
cutover or purge, replays its transaction log once into staged format-14 files,
validates them, and atomically swaps them in under the exclusive access lock,
keeping the old selector and `file-state/` directory under `.migration-backups/`.
For a format-11 or format-13 input, `OpenMode::InspectImmutable` and
`LiveReadOnly` leave the store untouched and report
`legacy_storage_migration_required`; a format-12 store opened read-only stays
readable as format 12. Format 10 and unknown formats
remain fail-closed (`unsupported_storage`). The format upgrade runs automatically
and format backup restore remains a library operation. The service moves any
project-local store to the channel state root on
activation and removes the project-side copy (no owner command returns a store to its checkout). Read-path indexes and planner statistics are in-format additions, not a
format change: every `OpenMode::Initialize` open creates a
missing additive index on the SQL tables (the history views use the file index)
inside its `BEGIN IMMEDIATE` install transaction and runs
SQLite's bounded `PRAGMA optimize` under the exclusive access lock; read-only and
inspection opens accept a store with or without them (see
`docs/project/storage.md#runtime-indexes-and-offloaded-worker-activity`). Initialize never opens an existing database file with a plain
descriptor (closing it would drop the process's POSIX locks and let another
process delete the live WAL/SHM); see `create_private_database` in
`crates/cortex-core/src/store/locks.rs`.

Read relevant `docs/project/` and `docs/features/` pages before nontrivial work; they define the current
product contract. Also read applicable `docs/project/` and `docs/features/`
pages as supplementary current summaries. The paths in the knowledge-harvest
skill also define output conventions for a harvested target project.
After behavior changes update README.md, SECURITY.md and affected documentation;
check links and commands against source. Keep secrets, private reports and raw
host logs out of repository documents and diagnostics. Report unrun checks.

For this release use semantic version 1.0.6. After any package payload
edit, regenerate its complete content hash with
`scripts/cortex-xtask.sh package stamp` before release-sensitive checks.
Run package, profile-generation and test checks sequentially in the same
checkout. Before handing any desktop .deb to the owner, require the exact archive to pass the installed-package real-input gate in docs/project/verification.md, sequentially on disposable virtual screens, never in the owner’s session. Use the smallest meaningful tests first. Source-only profile checks use
`scripts/cortex-xtask.sh profiles check` (it takes one positional action,
`check` or `write`; `check-generated` runs the contract, instruction and profile
checks together, and `package check` validates the stamp).

## Live and model-policy rules

Codex and Claude use the user's existing production native accounts. Do not
create test engine accounts, copy credentials, or run an isolated engine login.
Check native login status without printing credentials before relying on either
engine.

Default automated verification is no-paid: targeted `cargo test` runs, the
workspace package scripts and the no-paid desktop smoke. The only standing paid approval is the one
short light-model standalone Workspace Dev desktop scenario required below
(`owner-answer-2026-11-29-dev-deb`). For every other paid live check, require an explicit owner request for the current work naming the
mode and surface, and record its approval reference. Without that request,
report each applicable live check as not run with the blocker "paid live check
not requested by the owner". Approval covers only the named work, mode and
surface.

- **Standalone Cortex Workspace:** Run all functional checks of every change first
  in the checkout web loop described in [verification](docs/project/verification.md#fast-workspace-web-loop),
  with targeted no-paid tests, before any build. Build an archive only after they
  pass, once, and reuse it; reproduce and fix a problem found in a build through
  the web loop, not by rebuilding after each fix.
  As a final step, build one fresh **Dev channel** desktop archive (`cortex-workspace-dev`)
  only when the change affects packaging and package composition, the Tauri or native
  desktop shell, installation, service startup or service integration, or the
  owner asks for it. A service-internal or UI-only change does not by itself
  trigger the archive; use focused tests and the web loop for it. When triggered,
  pass the no-paid smoke and one short paid scenario on an owner-selected,
  currently supported light-tier model, and install that same archive on the
  owner's computer and leave it installed for inspection. Record the standing
  approval as `owner-answer-2026-11-29-dev-deb`; it covers one short scenario
  only, on the standalone Dev `desktop` surface. Follow the
  [desktop procedure](docs/project/verification.md#standalone-cortex-workspace-desktop):
  smoke supplies the exact-archive evidence for drive; both test by extraction
  with real HOME, keyring and existing native/gh logins, private per-run Dev
  XDG roots, private authenticated Xvfb for the required checks, and a
  disposable project. The separate host installation must not require the
  owner to type a sudo password. Never install, modify or restart the release
  package or service, or use or change the owner's
  projects, settings, registrations or stores during qualification. Observe
  the real window with XTEST input and screenshots or recordings.

On the standalone route, preserve the production-account rules above: no copied
credentials, test accounts or engine login; check native login status without
printing credentials. Use only an explicit owner-selected engine/model route
supported by current settings and observed host data; do not substitute or
automatically escalate. Heavy models remain prohibited in routine live
qualification.

The no-paid default automated suite
(`scripts/cortex-xtask.sh test-fast`, see
`docs/project/test-matrix.md`) cannot reach a paid engine and is not a
substitute for live qualification. Every paid live check requires an explicit
owner request naming the mode and surface; pass a reference naming that request
as its approval reference.

The default runner runs its steps one at a time under GNU `timeout`
(`--kill-after=5`; 900 s for build, 1140 s for cargo, and 600 s for npm), passes a 60-second per-test deadline to the Vitest suites, points
`HOME`/`XDG_*` at a scratch directory and runs cargo `--locked --offline`.
A missing prerequisite (cargo, npm, installed `node_modules`, GNU `timeout`)
fails explicitly with exit 2. Do not run an unbounded whole-workspace test
command. Targeted `cargo test` commands must also use GNU `timeout`; keep
package, profile and test checks sequential.


This release-verification obligation belongs to the owner of the Cortex
change. Run live workloads against a separate isolated project, never against
this checkout itself.

### Model-led interactive testing

Live acceptance of a client (the desktop window, a web page or an editor) is
operated by the testing model itself, step by step. At each step the model
observes the real isolated client (a screenshot it actually views, plus window or
store readback), chooses the next bounded action from that current state,
performs it (one input command, one click, one typed value) and inspects the
result. It diagnoses a deviation when it happens and never skips a required
observation. An unattended shell script, scenario runner, timed sleep, auto-click
flow or other playback must not stand in for the tester, and a long foreground
wait is not testing. Supported helpers are allowed for isolation, launch,
cleanup, single input commands, observation and evidence capture, and so are
checklists. Deterministic unit, integration and no-paid smoke checks and the
mandatory package and installed-package regressions are unchanged; they are not
live acceptance and do not replace it. The fixed Auto runner
(`scripts/qualify-dev-auto-driver.mjs`) is fixed check automation: its verdict is
store evidence for that one scenario, never the model-led observation of the
window.

Current limit: `qualify-dev-deb.sh drive` runs one trusted foreground executable
for up to 40 minutes and tears the private display down when it exits. It has no
hold-open or attach mode, so a model cannot operate that window step by step
through `drive` alone. This is a documented gap, not a waiver of the gate: report
the interactive observation as not run until a supported mechanism exists, and
keep the paid and archive-binding rules below unchanged.

### Standalone desktop testing procedure

Use the [binding verification procedure](docs/project/verification.md#standalone-cortex-workspace-desktop).
Run from the checkout, as the owner. Use `outside_command` for qualification;
the persistent installation requires an authorized full-host route. Set `archive`
to the absolute path printed by the build.

```bash
# Host facts only (display, logins, sudo, Docker, free space, tools); never fails on a gap:
bash scripts/qualify-dev-deb.sh probe
# Build once; use the absolute archive path printed by the Dev builder:
(umask 022; bash scripts/build-dev-deb.sh)
# No-paid preflight on the exact archive:
bash scripts/qualify-dev-deb.sh smoke --xvfb --archive "$archive"
# After the installed-package gate passes, install on the owner host and leave installed:
# For a local helper configured to require signed Dev packages, sign that exact archive first:
# scripts/cortex-xtask.sh update-sign "$archive"
env -u SUDO_ASKPASS bash scripts/qualify-dev-deb.sh install --archive "$archive"
# One short paid light-model desktop scenario (approval: owner-answer-2026-11-29-dev-deb).
# The driver is fixed check automation, not the model-led testing required above.
# SMOKE_DIR is the evidence directory of the successful private-Xvfb smoke of this archive.
bash scripts/qualify-dev-deb.sh drive --archive "$archive" --smoke-evidence "$SMOKE_DIR" -- /absolute/path/to/foreground-scenario-driver
# Delete named stale Dev build pairs only after all checks finish:
bash scripts/qualify-dev-deb.sh cleanup build-XXXXXXXX
# Disk hygiene (keeps the newest per channel; also automatic after every successful build):
scripts/cortex-xtask.sh clean-builds --dry-run
```

Smoke and drive extract with `dpkg-deb -x` into a private scratch directory,
run the service and desktop under private Dev roots, and remove scratch at
teardown. They do not register or test the owner-host installation. The install
command uses `sudo -n` and needs existing noninteractive authorization for the
machine's Cortex package helper or for apt. Only the separate manual
`install --askpass` mode can open a password prompt.
Use an authorized full-host route for installation; do not bypass host consent
or change sudo policy. If noninteractive authorization is unavailable, record
the failed or unrun installation rather than prompting for a password. Remove
only stale build files, not the installed Dev package.

Drive always runs on a private authenticated Xvfb (never the owner's display);
`--real-display` is for smoke only. Xvfb, xauth, mcookie, xdpyinfo, xdotool and xprop
are required, and a missing one exits 1. View PR addresses are recorded as digests in
`opener.sha256` and never handed to a browser (`--capture-opener` is accepted but
unnecessary).

The launcher verifies the exact archive (package name, manifest SHA-256,
bundled engines), extracts it without maintainer scripts and starts its service
and desktop with private Dev XDG roots and the owner's real HOME, session bus
and gh configuration. It unsets `CORTEX_ROUTING`. Smoke sends no task: it reads
back machine settings, the observed light route and the matching portable
default over the run's own socket, clicks the window and keeps a screenshot.
Before paying, the driver repeats the settings and route/default readback on
its own socket, confirms the route in the rendered app and checks native login
by exit code without printing credentials. A desktop window does not qualify
phone-width behavior; View PR needs an accepted task with a PR, Update needs
`taskWorktrees`, and older pages need a long enough conversation.

Environment problems are facts, not stops. For smoke and drive, exit 3 lists
unobserved steps; a refused noninteractive install is a separate failure.
Adapt where possible: use a private Xvfb, install what is missing,
ask the owner to sign in through the question route while other work
continues, or report the step as not run. Never present an unobserved step as
a pass. Build an archive once and reuse it (`--archive newest`); do not rebuild
packages repeatedly, and never write isolation infrastructure for a run.

# Automated test matrix and CI commands

> Status: migrated from the former ACP reference and rewritten for the Rust-only product on 2026-11-16. The Python test tree (`tests/test_*.py`, `conftest.py`, `pytest.ini`, `.venv`) was removed; Rust, Node and shell checks remain. Claims without a source path are unverified until reviewed.

This page documents the no-paid automated suite and its limits. Run all functional checks first in the [fast web loop](verification.md#fast-workspace-web-loop), with targeted tests, before any package build; build an archive only after they pass, and fix problems found in a build through the web loop rather than by repeated rebuilds. The [standalone Workspace Dev desktop checks](verification.md#standalone-cortex-workspace-desktop) require exact-archive smoke, a separate owner-host Dev installation and one short authorized paid light-model scenario when the stated packaging, shell, installation or service-integration criteria apply, or the owner requests them. Paid Paseo checks still require an explicit owner request naming `cli` or `desktop` and use the isolated dev Paseo environment. See [verification](verification.md) for per-surface commands.

The suites cover settings-only routing, exact model-policy validation and profile management alongside deterministic DAG scheduling, authenticated file/command/external MCP gateways, mandatory review, exact revision verification, steering, bounded recovery and unfiltered transcript replay. Historical paid qualification used the then-configured routes in an isolated test project; it is not evidence for current settings or a production route. The paid probes were not used in that campaign.

## Build profile

Debug and test builds keep only line tables (`[profile.dev] debug = "line-tables-only"`, dependencies without debuginfo, root `Cargo.toml`), so backtraces keep file and line. Full debuginfo had made each test binary about 500 MB, 79% of it debug sections, and a full run wrote 20-30 GB (2026-11-21).

## Where the tests are

| Surface | Location | Command |
| --- | --- | --- |
| Store, lifecycle, scheduler, routing, recovery, publication | `crates/cortex-core/tests`, unit tests in `crates/cortex-core/src` | `cargo test --locked --offline -p cortex-core` |
| Engine sessions, MCP gateway, permissions, tool schemas, instruction catalogue | `crates/cortex-engine/tests` | `cargo test --locked --offline -p cortex-engine` |
| ACP ingress: startup, schema, incoming journeys, Codex runtime and trust | `crates/cortex-acp/tests` | `cargo test --locked --offline -p cortex-acp` |
| Native host, settings, catalogue, routing, desktop journeys | `crates/workspace-service/tests` | `cargo test --locked --offline -p workspace-service` (the four worker-question restart journeys of `native_desktop` need `--features restart-census`, see below) |
| Remote access: pairing, durable approval and fail-closed revoke (failed registry save), damaged-state refusal, tunnel, refusal, restart, file permissions, link format, version probe and incompatible-version refusal (loopback only, no relay) | `crates/workspace-remote/tests`, `crates/workspace-service/tests/remote.rs` and the `remote_policy` unit tests | `cargo test --locked --offline -p workspace-remote`, `cargo test --locked --offline -p workspace-service --test remote`, `cargo test --locked --offline -p workspace-service --lib remote_policy` |
| Shared native client state, transport fixtures and stability | `crates/workspace-client-core` | `timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-client-core` |
| Request allowlist and bridge, desktop and phone profiles; the Android app's native side | `crates/workspace-client`, `apps/cortex-workspace-android/src-tauri` | `cargo test --locked --offline -p workspace-client -p cortex-workspace-android` |
| Native Slint startup and store-to-model updates (headless; private Unix socket, loopback pairing fixture, unavailable/unpaired handling, unchanged reads, joined shutdown) | `apps/cortex-workspace-slint-desktop/src/app_state/tests.rs`, `apps/cortex-workspace-slint-android/src/app_state/tests.rs` | `timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p cortex-workspace-slint-desktop -p cortex-workspace-slint-android` |
| Native Slint UI, desktop and Android crates (testing backend, `ElementHandle` queries, no display) | `crates/workspace-slint-ui/tests`, unit tests of `apps/cortex-workspace-slint-desktop` and `apps/cortex-workspace-slint-android` | `cargo test --locked --offline -p workspace-slint-ui -p cortex-workspace-slint-desktop -p cortex-workspace-slint-android`, `cargo test --locked --offline -p cortex-xtask pins` (Slint pins), `scripts/cortex-xtask.sh check-pins` |
| Native Slint design-system kit (tokens, controls, overlays and menus, motion and reduced motion, Markdown selection and copy, highlighting, fonts; testing backend, no display) | `crates/workspace-slint-ui/tests` (`foundation.rs`, `kit_controls.rs`, `kit_overlays.rs`, `kit_motion.rs`, `reduced_motion.rs`, `markdown.rs`, `highlight.rs`, `fonts.rs`, `input.rs`, `concept_e.rs`) | `umask 022 && timeout --kill-after=5 1140 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui`; one file: `... -p workspace-slint-ui --test kit_overlays`. The gallery capture (`crates/workspace-slint-ui/scripts/capture-gallery.sh`, private Xvfb, no paid run) is described in the [native design system](../cortex-workspace/native-design-system.md#gallery-and-screenshots); the gated webview comparison (`.design-evidence/s03/compare/run-compare.sh`, `run-surfaces.sh`) is described [there too](../cortex-workspace/native-design-system.md#comparison-with-the-webview); the comparison gate rules have their own display-free tests (`node --test .design-evidence/s03/compare/gates.test.mjs`) |
| Workspace wire contract | `crates/workspace-protocol/tests`, `packages/workspace-contract/test.mjs` | `cargo test --locked --offline -p workspace-protocol`, `node packages/workspace-contract/test.mjs` |
| Paseo store readers, Settings API, setup, channel settings | `crates/cortex-paseo-tools/tests` | `cargo test --locked --offline -p cortex-paseo-tools` |
| Generators, package identity, runtime payload, markdown links | `crates/cortex-xtask/tests/repo.rs` | `cargo test --locked --offline -p cortex-xtask` |
| Paseo plugin | `integrations/paseo/server`, `integrations/paseo/client` | `npm --prefix integrations/paseo run typecheck` and the `test:*` scripts |
| Workspace UI and domain | `packages/workspace-ui/test`, `packages/workspace-domain/test`, `apps/cortex-workspace-desktop/test` | `npm --prefix <dir> run test` |
| Workspace Dev extracted archive (manual, no paid calls) | exact local Dev `.deb` (manifest SHA-256, bundled engines), extracted with private Dev XDG roots and the owner's real HOME, keyring and logins; private Xvfb or the owner's display; XTEST and screenshot; unobserved steps exit 3 | `bash scripts/qualify-dev-deb.sh probe` (host facts, no build), then `bash scripts/qualify-dev-deb.sh smoke --archive newest` or `smoke` (see [desktop verification](verification.md#standalone-cortex-workspace-desktop)); not part of `test-fast` or the installed-package gate |
| Environment preflight, rule files (no default protection), build hygiene | `native_preflight` unit tests, `crates/cortex-core/tests/steering.rs`, `crates/cortex-core/tests/recovery_context.rs`, the `rule_files_are_writable` test in `native_project`, the `builds` unit tests | `cargo test --locked --offline -p workspace-service --lib -- native_preflight rule_files_are_writable`, `cargo test --locked --offline -p cortex-core --test steering --test recovery_context`, `cargo test --locked --offline -p cortex-xtask --bin cortex-xtask builds` |
| Workspace busy state | `tests/workspace-busy.test.ts` | its Vitest config `tests/workspace-busy.vitest.config.ts` |
| Project-local scratch (`.tmp` creation, local Git ignore, temp variables, system-temp refusal, the service's own temp directory, the project observation ignoring `.tmp`) | `project_tmp` unit tests in `crates/cortex-core`, `service_tmp`, `native_command_live`, `native_mcp` and `native_effects` unit tests in `crates/workspace-service`, `scratch_tests` in `crates/cortex-xtask` | `cargo test --locked --offline -p cortex-core --lib project_tmp`, `cargo test --locked --offline -p workspace-service --lib -- service_tmp native_command_live socket_runtime project_scratch`, `cargo test --locked --offline -p cortex-xtask --bin cortex-xtask scratch_tests` |

Run Rust tests under `umask 022` with `~/.cargo/bin/cargo`, `--locked --offline`, GNU `timeout` and sequentially.

The four worker-question restart journeys of `native_desktop` (`question`, `question-term`,
`question-delayed-exit`, `question-fence`; mandatory in `test-fast`'s `cargo` step) take their
recovery-fence candidates from a per-journey peer registry, which needs the test-only
`restart-census` feature: `test-fast` passes `--features workspace-service/restart-census`
and sets `CORTEX_REQUIRE_RESTART_JOURNEYS=1`, and the optional container test run
(`packaging/container/build.sh ... test`) passes the feature too. The plain package command
above still runs the rest of the target and prints `NOT RUN: restart journey ...` for these
four (never a pass); with `CORTEX_REQUIRE_RESTART_JOURNEYS` set and no feature it fails at
once. Focused runs:

```bash
umask 022
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --features restart-census --test native_desktop -- worker-question-restart-probe
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --features restart-census --test native_desktop -- restart-expected-failures-probe
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --features restart-census --lib -- native_recovery::
```

Both the focused selector and the default run execute each restart journey under one bounded
runner (60 s, 120 s for `question-fence`), so a stall in the gate itself, including an
unanswered service RPC or a persistent `stale_version` reply, ends with the restart census.
`restart-expected-failures-probe` checks that entry against both faults.

See [verification](verification.md) for the registry, the hold and negative-control cases,
the failure records and what the runtime retains of them.

The default `native_desktop` target runs the external MCP terminal-answer journey
with scripted Codex and Claude adapter peers. It checks one authorized call, one
recorded result and one completed direct answer per route, with the argument and
full parameter digests verified separately. This is not real-model or rendered
UI evidence. To run only this journey:

```bash
umask 022
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --test native_desktop -- terminal-mcp-probe
```

The no-paid `native_desktop` peer scenarios use disposable projects and scripted ACP sessions:

- `peer-multi-coordinator-probe` follows a question from one coordinator to another and the reply back to the original coordinator. It checks sender identity, reply correlation, one delivery in each direction and isolation from a third task.
- `peer-checkout-yield-probe` exercises a cooperative checkout handoff and recovery of the original holder.
- `peer-owner-wait-probe` registers an owner's instruction to wait for a named task. The next assignment starts after that task finishes. External operations have their own status.
- `command-wait-probe` copies references from MCP replies into `command_wait` and `command_status`. It includes a Claude ACP Auto-routed command and a Codex ACP worker reading settled exits 0 and 7 directly and through retained output.

The no-paid `native_desktop -- native-fastpath-probe` journey passes an authors
list typo and a permission policy change through the native service with scripted
ACP peers. It checks Fast and Deep routing respectively, and binds an independent
review and a single passing verification command to each change. Retained events
provide the counts for clarifications, replans and verification runs.
The cases can also run individually with `native-fastpath-authors-probe` and
`native-fastpath-permission-probe`.

The no-paid `native_desktop -- main-review-lease-probe` scenario exercises two ordinary Workspace tasks in a shared Git checkout. One holds a checkout-wide review while a waiting writer starts in an isolated worktree. The scenario checks that the worker reads the current uncommitted inputs, that the shared checkout remains stable during review, and that the integrated result passes verification. It also checks the staged and untracked files after integration. An Auto host rerun closes a failed check using the exact assignment checkout, and a host command started outside that checkout receives no assignment binding.

The no-paid `native_desktop -- sprint-dirty-parallel-probe` scenario exercises a Hybrid sprint in a shared project with uncommitted inputs. A second member starts independent workers while the first member is active. The scenario checks the recorded integration order and reads back the new source file, lockfile change and ignored binary evidence in the shared checkout.

The no-paid dependency scenarios use the native service pump and scripted ACP workers. Run the `native_desktop` test target with `dependency-pump-live-probe` for delivery to a running worker, `dependency-pump-checkpoint-probe` for a single-slot continuation, or `dependency-pump-restart-probe` for recovery after a service restart. Each checks the assignment identity and the producer result.

The orchestration journeys of a local handoff and of a review repair run as explicit modes, with scripted no-paid peers and disposable stores. `native_desktop -- handoff-pump-probe` and `-- handoff-pump-interrupt-probe` drive the real runtime pump: a failed producer is handed to a different role while an independent branch keeps its running assignment and the consumer starts after the replacement completes; an interrupted coordinator records the one allowed fallback and assigns nothing twice. `native_sessions -- local-handoff`, `-- review-cross-branch`, `-- review-local-repair` and `-- review-rebind-limit` (all four run with `-- release-journeys`) cover the session-level handoff, an A+B review repair with a fresh independent review, a one-file repair that invalidates exactly one prior read and preserves two completed branches before focused runtime verification, and the second misbound review finding that falls back to repairing every branch. The `native_sessions -- review-missing-evidence` journey submits a finding for a missing transcript, collects it on a read-only assignment and checks that the next independent review receives the report while the project files retain their original contents. A journey that cannot run because the verification sandbox is unavailable is a non-pass (exit 3) in every invocation, including the default `native_sessions` run; `CORTEX_TEST_RELEASE_JOURNEYS_UNAVAILABLE=1` forces that outcome to observe it.

`native_desktop -- handoff-pump-scope-recovery-probe` checks that an out-of-scope
defect reaches ordinary planning with the exact reason and required path while
independent work completes. The Core `obstacles` handoff tests also cover the
provenance and scope of repairs created by independent review.

`native_desktop -- compacted-wait-probe` drives two no-paid worker wakes,
one for an owner answer and one for a command receipt. The peer sends completed
compaction metadata on each wake and requires a fresh capsule on the following
prompt. The store records one delivery and a result from the same attempt.

The runtime wait projections run through a real service restart: `native_desktop -- waits-restart-handoff-probe` (the coordinator's handoff turn stays open while the producer's branch and its dependent wait; a started handoff is not replayed after the restart and ends its wait with its one recorded fallback) and `-- waits-restart-outage-probe` (a supported host is unreachable, so the producer's branch waits for a scheduled recheck that survives the restart unchanged). Each reads the task through the service's own `tasks.get`, `tasks.page` and `tasks.board` replies before the restart, after it, and after the owner closes the task, requires the board and the task pages to carry the same waits as the detail (the window never reads the detail), and, with `CORTEX_WAITS_RESTART_EVIDENCE` naming a directory, writes the replies to `waits-restart-<variant>.json`. `packages/workspace-ui/test/orchestration-owner-view.test.tsx` reads those recorded replies through the real port and checks that future-wait cards stay absent when the same variable is set; without it those two tests are skipped, which the release record reports as not run.

`native_desktop -- stage-steering-restart-probe` sends “Сделай только для stage”
once during execution. The no-paid coordinator amends only the pending stage.
After a service restart, the probe checks that the same execution produces one
authenticated stage write, preserves the other output, and includes the
stage-only value in the final synthesis, with no further owner input.

The broker suite forces a random token whose first byte is `-`, then checks that the stdio relay still connects and advertises tools. It also checks an MCP child that exits before `tools/list` and prompt-level error classification, and that a relay exits as soon as its broker goes away even while the engine keeps the relay's stdin open (the relay never waits for its blocked stdin read; an engine that waits for that relay would otherwise never exit, and restart recovery would hold the task on the unconfirmed process).

Focused no-paid checks for routing and delegation are the `cortex-core` routing/scheduler tests, the `workspace-service` `routing_management`, `native_routes`, `settings_view`, `defaults_profiles` and `mcp_management` tests, and the `cortex-engine` `instruction_catalogue` and `gateway` tests. They cover configured grants versus session attachments, role/engine filtering, bounded sanitized summaries, composed prompts, source-bound exact model and effort, owner pins, policy/support conflicts before worker prompts, and plan/retry/fix propagation, using fake engines. Scripted reasoning does not establish real-model delegation choices, and none of these establishes rendered settings UI behavior, production migration or a paid engine result. Positive fixtures must write the minimum exact owner policy into disposable project or HOME/XDG roots; no global production template or unknown-model enablement is permitted.

The separate namespace visibility cases require working user namespaces and remain explicit fail-closed outcomes when unavailable; fixtures are not relocated to pass (see [verification](verification.md#native-command-namespace-checks)).

## Owner-approved project CI

The project release tests use disposable Git projects and an offline GitHub
response fixture. The core tests exercise owner approval, replay and explicit
rollback, exact CI receipt binding, and invalidation after reopen. Workspace
service tests cover policy discovery, the raw Git tree and index comparison,
and failed or incomplete GitHub evidence. Desktop bridge tests cover the
local-origin and paired-phone boundaries.

```bash
timeout --kill-after=5 600 ~/.cargo/bin/cargo test --locked --offline -p cortex-core --test project_release
timeout --kill-after=5 600 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --lib -- project_release github_release_evidence release_discovery
timeout --kill-after=5 600 ~/.cargo/bin/cargo test --locked --offline -p workspace-client project_release
```

## Local plugin prerequisites

Before the default suite, run sequentially:

```
npm --prefix integrations/paseo ci
npm --prefix integrations/paseo run typecheck
```

The local fake endpoint needs the locked `ws` and `@getpaseo/protocol/messages` imports. Plugin test scripts require Node support for `--experimental-strip-types`. Missing startup output is a failure, never a successful binding or a skip; see [verification sequencing](verification.md#sequencing).

## Focused Paseo plugin checks

Run these no-paid scripts after the local prerequisites above:

```
npm --prefix integrations/paseo run test:display
npm --prefix integrations/paseo run test:terminal-status
npm --prefix integrations/paseo run test:command-stop
```

Select `test:display` for worker display, assignment-prompt and activity models; `test:terminal-status` for terminal outcome reconciliation; and `test:command-stop` for command list/stop RPC and client state. They are not rendered GUI checks.

The Paseo store readers (worker history, worker results, command-stop, pipeline, project root, task binding) are Rust: `crates/cortex-paseo-tools` serves them for the `cortex-acp` launch, and `server/store-reader.ts` runs it. After changing either side, run both, sequentially:

```
timeout 900 cargo test --locked --offline -p cortex-paseo-tools
npm --prefix integrations/paseo run test:store-reader
```

The cargo parity tests compare the Rust binary byte-for-byte with golden outcomes recorded once from the former Python readers and Python management API (`tests/parity-golden.json`, `tests/config-parity-golden.json`) on fixture format-12 stores and fixture homes. The test needs no Python, and the oracle can no longer be re-run. `tests/config_parity.rs` (with `tests/config_parity/workflows.rs`) covers each read, request-shape refusal and write workflow of `cortex-paseo-tools config` (defaults, routing, MCP servers, connections, profiles, default preset, project ceiling, catalogue refresh, discovery and onboarding: successes, read-back, stale revisions and validation refusals); only the two native message texts declared by the reused producers' fixtures are accepted as differences, and only timestamps (plus revisions derived from timestamped documents) are normalized. It also checks that the documented native limits refuse with `config_api_unavailable` and change no file. `test:store-reader` needs the `cortex-paseo-tools` debug build the cargo test leaves in `target/debug`, and additionally drives each operation class through the real plugin handlers with `PATH` emptied.

The preset workflows account for the current public asset and the auxiliary
file created by Apply preset. They check the exact shipped routing and defaults
on disk, the review baseline and the auxiliary file's contents and private mode.

For native queue/edit/send/retry or provider-delivery changes, discover the installed Metro bundle read-only, then supply that exact path:

```
find /opt/Paseo/resources/app-dist/_expo/static/js/web -maxdepth 1 -name 'index-*.js' -print
npm --prefix integrations/paseo run test:native-queue -- /absolute/path/from/discovery/index-HASH.js
```

An absent, ambiguous or incompatible bundle is a blocker, not a skipped pass. This executes selected installed helpers with stand-ins and the Cortex provider; it does not launch or modify Paseo, prove pixels/focus, or make a paid call. See the [complete plugin inventory](verification.md#paseo-plugin-integrationspaseo) for the other scripts and the installed-question component check.

## The non-paid default command

Run the fixed entry point from the checkout (also supported when tracked files are read-only):

```
scripts/cortex-xtask.sh test-fast
scripts/cortex-xtask.sh test-fast --list
scripts/cortex-xtask.sh test-fast --affected BASE
scripts/cortex-xtask.sh test-fast --affected BASE --list
```

`--affected BASE` is opt-in; the default plan is unchanged and stays the complete suite. It diffs against the merge base with `BASE` (tracked and non-ignored untracked changes, both sides of renames) and uses locked, offline `cargo metadata` to test only the changed workspace packages and their reverse dependencies. The `build` step always remains, and a change limited to Rust test files omits the JavaScript steps. It falls back to the full plan, announced on stderr, for shared paths (manifests, tooling, non-Rust files), unclassified paths, no observed change, a directly affected package the runner does not test, or any discovery failure. It cannot be combined with `--only` or `--skip`; `--list` previews the selection. Selection logic is covered by unit tests in `crates/cortex-xtask/src/testrun_affected.rs`; no whole-suite timing is claimed.

Two wait tests in `native_runtime.rs` (`pump_tests`) advance Tokio virtual time instead of sleeping, and the former `channel_identity`, `contract` and `native_core` protocol test programs are one `protocol` integration test: filter with `cargo test -p workspace-protocol --test protocol MODULE::TEST`.

`test-fast` is the Rust `cortex-xtask` command. It checks `timeout --version` on the invoking `PATH` and falls back to `gnutimeout --version` if needed. Only a successful GNU coreutils version probe qualifies; the runner uses that exact executable with `--kill-after=5`. No step runs in parallel with another:

| Step | Directory | Command | Bound |
| --- | --- | --- | --- |
| `build` | checkout | `cargo build --locked --offline -p cortex-acp -p cortex-paseo-tools -p workspace-service` | 900 s |
| `cargo` | checkout | `cargo test --locked --offline` for `workspace-protocol`, `cortex-core`, `cortex-engine`, `workspace-service`, `cortex-acp`, `cortex-paseo-tools`, `cortex-xtask` | 1140 s |
| `desktop` | checkout | `cargo test --locked --offline -p cortex-workspace-desktop --no-default-features` | 900 s |
| `ui` | `packages/workspace-ui` | `npx --no-install vitest run --testTimeout=60000` | 600 s |
| `remote` | checkout | `cargo test --locked --offline -p workspace-remote -p workspace-client -p cortex-workspace-android` | 900 s |
| `desktop-ui` | `apps/cortex-workspace-desktop` | `npx --no-install vitest run --testTimeout=60000` | 600 s |
| `phone-ui` | `apps/cortex-workspace-android` | `npx --no-install vitest run --testTimeout=60000` (the Android app's shell test) | 600 s |
| `paseo-typecheck` | `integrations/paseo` | `npm run typecheck` | 600 s |
| `paseo-<name>` | `integrations/paseo` | one per `test:*` script in `package.json`, except `test:installed-questions` and `test:native-queue`, which need the explicitly supplied installed Metro bundle path described above | 180 s each |

`--only NAMES` and `--skip NAMES` take comma-separated step names; an unknown name fails. Any nonzero step makes the final exit nonzero, while later steps still run. The runner points `HOME` and `XDG_CONFIG_HOME`/`XDG_STATE_HOME`/`XDG_CACHE_HOME` at a fresh private scratch directory outside Git, keeps `CARGO_HOME`/`RUSTUP_HOME`, sets `CORTEX_WORKSPACE_CHANNEL=dev`, removes `CORTEX_WORKSPACE_RELEASE_AUTHORIZED` and points `WORKSPACE_TEST_SERVICE_BINARY` at `target/debug/workspace-service` for the `cargo` and `desktop` steps; no dependencies are installed by the runner. The `build` step rebuilds the service those tests launch, so an older build is never tested. A missing prerequisite (`cargo`, `npm`/`npx`, installed `node_modules`, GNU `timeout`) exits 2 with an explicit message, never a silent skip. Test steps inherit the invoking shell's `TMPDIR`. If `/tmp` is out of quota, choose a writable absolute temporary directory with sufficient space (for example `TMPDIR=/var/tmp` where available). Keep `HOME` and `TMPDIR` of the invoking shell outside **every** git repository, ancestors included: the storage guards refuse to treat a directory inside a checkout as a user home, and a scratch home under a dotfiles repository produces false failures far from their cause.

On failure, Rust test steps emit at most 32 validated test names from the libtest failure summary. If Cargo identifies an unsuccessful test executable without a test name, the runner reports its basename. These markers supplement the step exit code and timing. Compilation errors and failures without an identifiable test or executable still fail the step.

The earlier Python runner's timing observations (eight pytest workers, batch grouping and the 2026-10 and 2026-11 baselines) described a suite that no longer exists and are not carried forward; retain exact counts, skips and exit codes from each run instead.

The `cargo` step is the longest one. On an idle 20-core host with a warm target directory its test binaries ran for about 790 s in total: the `native_desktop` journeys about 190 s, `native_sessions` about 155 s, the `workspace-service` unit tests about 90 s (plus their compile), `cortex-acp` `incoming` about 85 s, `worker_roles` about 45 s and `task_facts` about 35 s. A run that also rebuilt the changed crates took 944 s, more than the former 900 s bound. A cold or changed build adds its compile time and a loaded machine slows every binary, so the step is bounded at 1140 s: the runtime's final verifier allows 20 minutes of child execution per command and the step leaves 60 s of that for the runner's own startup and teardown. Run the step alone with `scripts/cortex-xtask.sh test-fast --only cargo` and read its `Step N: exit=…, …s` line for the current duration.

The tests do not depend on the machine's other work. The `native_desktop` and the other service test processes get a private heavy-command admission namespace (`CORTEX_RESOURCE_NAMESPACE`, set before `main` by `tests/support/hermetic.rs`), because the heavy-command slots are otherwise one host-wide lock shared with the running Cortex service and with the verifier that runs the suite. Without it, a verification command of a fixture service (any `*.sh` or build tool) waited behind unrelated builds, reported `NATIVE_RESOURCE_WAITING` with reason `heavy_command_slot` and never started. When a checkpoint wait in `native_desktop` times out, its panic message names the elapsed time and the task's state, nodes and recent events.

### Nested-sandbox portability

For final runtime verification, use the [bounded verification command groups](verification.md#running-the-suite-inside-a-runtime-sandbox), not the aggregate command. The verifier's current 20-minute per-command deadline does not cover the sum of the suite's step deadlines.

The default suite may itself run inside Cortex's runtime verification sandbox. Lifecycle verification uses a test-only launch seam, not a nested sandbox; real subprocess outcomes, retention, cancellation and revision checks remain exercised. Production sandbox preparation remains fail-closed and has no bypass. Fixed git-context commands use a separate test-only preparation seam. Tests that execute a real confined command assert explicit fail-closed preparation where Landlock is unavailable, never an inferred pass. See [verification](verification.md#running-the-suite-inside-a-runtime-sandbox).

### Release-grade run

For a release-grade run, verify in a throwaway clone rather than the working checkout: `git clone --no-hardlinks`, overlay the working diff, stamp there (`scripts/cortex-xtask.sh package stamp`), then run the command above. The stamp must reproduce byte-identically in the real checkout.

## Opt-in installed-binary checks (no paid call)

The bundled codebase-memory restart regression uses the staged package's actual
`codebase-memory-mcp` executable, the native host and scripted OpenCode and Codex
ACP peers. The OpenCode peer receives its relay over ACP. The Codex peer receives
its relay through the launcher. Each exercises tool discovery and `list_projects`
on a long checkout before and after the host reopens and issues a new worker
assignment. The fixture checks the fallback runtime and binds both completed
calls to distinct worker channels. Supply an absolute path to the executable
from the extracted candidate and a short, writable absolute parent for the
fixture's private runtime directory.

```bash
umask 022
CORTEX_TEST_BUNDLED_CBM="$extracted_cbm" \
CORTEX_TEST_CBM_RUNTIME_PARENT="$short_runtime_parent" \
timeout --kill-after=5 900 scripts/with-build-storage.sh ~/.cargo/bin/cargo test --locked --offline \
  -p workspace-service --test native_sessions -- bundled-mcp-restart
```

This verifies the package's CBM payload through the source-built native host.
Running the packaged service with the real adapters is a separate check.

The Python tests that exercised a real installed Codex or OpenCode binary against a loopback fake model provider (`CORTEX_PINNED_CODEX_BINARY`, `CORTEX_PINNED_OPENCODE_BINARY`, `CORTEX_CODEX_ACP_TEST_PACKAGE`) were removed with the Python suite and have no Rust replacement; the Rust fake-engine tests and the no-paid installed gate in [verification](verification.md#installed-desktop-real-input-gate) do not qualify a real Codex or OpenCode binary. Report those checks as not run. Dated 2026-09 and 2026-10 observations of the former tests are retained in the engine pages as history only.

Two Rust tests run the installed engine bundle without a prompt, a synthetic key, a disposable engine home and the network cut off by `unshare -rn`. Both are explicitly ignored unless the bundle is named, and require `unshare`:

- `CORTEX_REAL_CODEX_BUNDLE=/usr/lib/cortex-workspace/engines timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-service --test codex_real_chain -- --ignored` runs codex-acp and Codex App Server behind the native launcher with a fixture plugin and owner MCP server, and requires that a Cortex session starts only its relay (a control launch without the thread feature config must start the plugin's server).
- `CORTEX_REAL_CLAUDE_BUNDLE=/usr/lib/cortex-workspace/engines timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p cortex-engine --test engine real_claude -- --ignored` starts four claude-agent-acp sessions at once, twice, and requires `session/new` and the routes' configure calls to keep the transport.

They establish start-up and configuration behaviour of those exact installed versions only, not model, tool or desktop behaviour.

## Why a default run cannot start a paid campaign

Nothing in the default suite can reach a paid engine, and this is enforced in the product, not by convention:

- The paid probes (`cortex-paseo-tools probe-codex` and `probe-claude`) refuse to do anything unless **both** `--i-authorize-paid-call` and a non-empty `--approval-ref` are supplied (they also require `--adapter` as an absolute executable path). Either flag alone exits non-zero before any engine is loaded. The default suite never passes them.
- Tests that spawn the real `cortex-acp` run against a fresh temporary `HOME`/`XDG_CONFIG_HOME`/`XDG_STATE_HOME` with no connections configured, so `session/prompt` fails closed at route resolution before any engine process could be launched, regardless of which engine binaries happen to be on `PATH`.

A live campaign therefore requires an explicit, separately authorized invocation. It cannot be reached by running the test suite.

## CI note

CI jobs should run as a non-root user so permission-denied cases are not bypassed. Current totals depend on the checkout and environment; record the exact passed, skipped and failed counts from each run rather than relying on earlier recorded counts. Remaining conditional guards are platform guards (user namespaces, POSIX FIFO support, symlink support, `tmux` presence) whose logic is also covered by unconditional tests; they are not the sole coverage of any mandatory case.

Settings-only routing and install behavior and profile deletion are covered by the `workspace-service` and `cortex-paseo-tools` suites and the Paseo `test:config`/`test:settings` scripts. No-paid tests do not establish production migration, installed desktop reachability or a paid route. Migration tests use disposable fixtures.

### Project runtime store ignore invariant

The `workspace-service` and `cortex-core` suites check Git effective ignore semantics, digest/replay/no-follow and authority protections, native result boundaries, consented deletion and command completion. These are isolated no-paid runtime tests, not Desktop or native-model evidence. See [ignore boundary limits](../features/permissions-and-containment/index.md#runtime-store-ignore-protection).

## Cortex Workspace local slice

The Workspace checks are listed with their commands in [verification](verification.md#cortex-workspace-local-slice-checks-no-paid-plus-container). The test files, grouped by area:

- Wire contract and generation: `crates/workspace-protocol/tests/contract.rs`, the Node vectors in `packages/workspace-contract/test.mjs`, and `scripts/cortex-xtask.sh generate-contract check`.
- Pins and prerequisites: `scripts/cortex-xtask.sh check-pins`.
- Adapter, identity, projections, outbox, decisions, starts and results: the `workspace-service` tests (`task_actions`, `task_facts`, `service`, `native_sessions`, `native_desktop`) and `crates/cortex-core/tests/outbox.rs`.
- Rendered layout geometry: `packages/workspace-ui/test/layout-fit.mjs` with `layout-fit.driver.mjs` (a Node driver over the C WebKitGTK window in `test/rendered/`; no Python). The Docker run, its widths and its limits are in [verification](verification.md#cortex-workspace-local-slice-checks-no-paid-plus-container). The source-level layout rules are pinned by `packages/workspace-ui/test/layout.test.tsx` and `packages/workspace-ui/test/interface-rules.test.ts`, which also forbid a stylesheet from styling by `data-why` or printing it with `content: attr()`.
- Service, journey and integration: `crates/workspace-service/tests/native_desktop.rs`, `service.rs` and `cold_start.rs`.
- Worker profiles: `crates/workspace-service/tests/worker_roles.rs` exercises canonical profiles and retained role identities through the real runtime, gateway and relay. The recording no-model peer checks base instruction delivery, the capsule, the served catalogue, read tools, write refusals and result publication. For review it covers APPROVE, REQUEST_CHANGES and BLOCK. Each check prints PASS, FAIL, GAP or NOT_RUN with its reason. FAIL fails the run.
- Channel stores: `crates/cortex-core/tests/storage_location.rs` and `store_format12.rs` (both private paths, release/dev separation and format-11 migration), plus the `workspace-service` coexistence and unowned-dev-store refusal tests.
- Python-era projects: real format-11 and format-12 samples written by the retired Python runtime (`tests/fixtures/python-era/`, provenance and SHA-256 list in its `PROVENANCE.md`) are exercised without Python or network by `crates/cortex-core/tests/migration.rs` (verified upgrade with data parity; an unsupported format-11 shape rolls back with the main database unchanged) and by the `python-era` cases of `crates/cortex-acp/tests/incoming.rs` (helpers in `tests/support/python_era.rs`, fake engines, Dev channel): format 11 and 12 opens, read-only old sessions (`legacy_session_read_only`), a new session, format-10/unknown refusals with unchanged files, wrong root (`project_storage_mismatch`) and legacy root. Run `timeout --kill-after=5 1500 ~/.cargo/bin/cargo test --locked --offline -p cortex-acp --test incoming -- python-era` under `umask 022`.
- Notifications: `crates/workspace-service/src/notifier_tests.rs` (`notifier::tests`) checks the mapping from runtime tasks, owner board and pending decisions to each kind and target (and what stays quiet), one notification per task or sprint with replacement and withdrawal, the focused place, kinds turned off and the first start, a click on a raised id with its token, the claim and the one-minute pending target, the window report's shape and the launch command; `the_service_raises_and_receives_the_click_on_a_private_bus` is ignored by default and runs with `--include-ignored` where `dbus-daemon` exists, on a private bus in a temporary folder (never the owner's session bus): a stand-in server answers `Notify`, sends `ActivationToken` and `ActionInvoked` to the sender and receives `CloseNotification`. On the same kind of private bus, `live_notifier_reads_only_the_changed_task_and_persists_only_new_state` checks startup and broadcast-gap recovery, counts notification reads and file replacements during committed history and progress, and observes a question raised and withdrawn. Run both with `cargo test -p workspace-service --lib notifier::tests -- --include-ignored` under the bounded runner. `session_bus::tests` checks the wire layout and the parser. `packages/workspace-ui/test/notifications.test.tsx` checks the window's own question notifications; `packages/workspace-ui/test/notification-clicks.test.tsx` checks each target's place, stale-target fallbacks, the accepted click shapes, focusing a tab that already shows the place, revealing the question or result card, a window started by a click opening its target, the focus report, and the fallback to the window's own notifications when the service does not raise them. The desktop crate's `navigation::tests` and the `policy` test check the target and request shapes and the phone refusal (without the `desktop` feature); `workspace-client` bridge tests check the `notification_open` event. The desktop `notification::tests` checks the window's payload; `delivery_and_click_on_a_private_bus` is explicitly ignored unless run in a disposable container under `dbus-run-session` with `CORTEX_NOTIFICATION_TEST_BUS=private-container`.
- Packaging and channels: `crates/cortex-xtask/tests/repo.rs` (identity, runtime payload with no Python and no `src/`, 23 worker skills) and the `cortex-xtask` unit tests for the Debian version, channel overlay and installed gate. The rendered journey, its series runner and its image recipe are `cortex-xtask` commands (`check-rendered`, `journey-series`, `rendered-image`, `rendered-scrollbar`); their unit tests cover the visual judge, the series evidence rules, web-process termination accounting, the stale accessibility-node rule and the attachment stage's fixture PNG, base64 and prompt-delivery rule, and the journey itself needs Docker and a built archive directory (see `docs/project/verification.md`).
- Domain and presentation packages: `npm` test scripts in `packages/workspace-domain`, `packages/workspace-ui`, `apps/cortex-workspace-desktop` and `prototypes/cortex-workspace/desktop`.

Passing counts change with the suite and are not evidence on their own; the retained command receipts are.

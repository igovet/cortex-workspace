# Verification

Commands below are taken from `AGENTS.md`, `README.md`,
`docs/project/test-matrix.md`, the package scripts, the `scripts/*.sh`
wrappers and the `cortex-xtask` / `cortex-owner-tools` usage text. The product contains no
Python. Release checks use Rust, Node and shell. CI also uses Java for lifecycle
model checking. `scripts/cortex-xtask.sh`
and `scripts/cortex-owner-tools.sh` build the tool offline with the checkout lockfile
and run it. Run Rust builds and tests under `umask 022` with `~/.cargo/bin/cargo`.

## Verification coverage

### Credential-file review coverage

Reviewers read templates named exactly `.env.example` as ordinary text at the
project root or in ordinary subdirectories. Normal line coverage applies. A
property-only receipt from an earlier review cannot satisfy a text read.
Resumed reviews use the same rule when reading an older packet. The original
event, file hashes and assigned read scope stay unchanged.

Changed credential files, including all other `.env` variants, are never sent to a
reviewer as complete text. The review packet marks them
`review_content: "sensitive_properties"`. A reviewer may use
`project_read` with `metadata_only: true` (optionally naming
`property_names`); the runtime hashes the exact file and records only property
names and boolean presence. Values are not returned, retained in receipts, or
included in diagnostics. A normal or partial `project_read` does not satisfy
this requirement. If the hash-bound property receipt is absent or stale, the
file remains a missing review item; if the required properties cannot be
checked, the final result must disclose that limitation as unverified.

Plan a real check for every changed surface before work starts; the
[orchestrator reference](../../skills/orchestrator/references/verification-coverage.md)
sets out portable GUI, installation, runtime and documentation coverage using
the target project's own policy. Use the full documented suite when policy
requires it or when diagnosis cannot bound the impact. A focused selection needs
coverage for the affected behavior and dependencies and keeps all applicable
required checks. The release readiness checks on this page still apply.
For this Cortex checkout, UI changes use
the type-check and applicable `npm --prefix packages/workspace-ui run test` scripts
below; rendered checks follow the standalone desktop procedure. Installation or
packaging changes need the documented real install in a disposable environment.
Runtime/protocol changes use focused tests and the no-paid smoke harness where
applicable. The Cortex-specific live policy and isolation rules remain below
and in `AGENTS.md`, not in portable coordinator guidance. Close every
check that can be performed in the authorized environment. An unrun or
unverified check needs a concrete blocker, and synthesis discloses it unless
closed by retained exact evidence. Runtime final verification can close a
declared-command gap with identical argv, complete exit-0 execution and
untruncated runtime-owned output on the current reviewed revision, with a digest
matching the gap author's runtime-observed publication or review binding. Execution
order does not matter when those digests match. The runtime retains the command
reference as `closed_by` and rederives it on reads and synthesis; missing/different
author bindings, model claims, failed/incomplete evidence and stale revisions do
not close it.
The `CHECK_EXECUTION_STARTED` marker alone is diagnostic and never closes a gap.

A worker's failed check is closed only by an exact later passing rerun of the same argv and cwd; that exact rerun may cross between `command_run` and `outside_command` in either direction, preserving both receipts and their operation/profile provenance, while a same-operation profile change still never matches. A supported syntax, regex, or statically proven literal-expectation error in the worker's own bounded, self-contained standalone Python probe may instead be retracted by a later verified passing correction; the failure stays as `retracted` history and is never a pass. A supported standalone-Python probe mistake or a direct Python script's argparse startup error (exit code 2) may instead be superseded by an explicit `command_correction` (`superseded` history, never a pass). A complete whole-tree `git diff --check` whose whitespace diagnostics name only paths reserved by sibling writers of the same plan revision is `not_attributable` and does not fail the submitting check. Runtime verification failures and real project test/lint/build failures are never retracted (see [check history](../features/orchestration/index.md#check-history-and-current-outcome)). The Rust check-history, correction, retraction and evidence-strength cases are in `cargo test -p cortex-core --lib worker_checks` and `cargo test -p cortex-core --test lifecycle_parity resolved_check_history_is_rederived_at_completion`.

When a faulty driver prevents an exact rerun from demonstrating a criterion,
the worker can identify the criterion, explain the correction and reference a
separate verified passing command from the current checkout. Each failed
receipt remains in the report. An independent reviewer must evaluate each
proposed replacement against its criterion before approving the report.
Acceptance of that evidence applies only to the named criterion. Runtime
verification and unrelated checks retain their own requirements.

The task capsule records Git status at startup in `environment.facts.git.status`.
For `not_a_repository`, workers use filesystem checks for file claims. If the
checkout changes during the task, workers check its current repository status
before choosing a Git-dependent probe. If a worker nevertheless runs `git check-ignore`
in a non-Git folder and Git returns exit 128 with `not a git repository`, the
receipt is retained as a technical environment limitation, not as a verified
check failure and never as a pass. The open check remains in the acceptance
gate; the worker must not repeat the inapplicable argv. Any applicable
replacement is a separate check with an explicit reason and its own receipt.
This is distinct from a normal `git check-ignore` result (exit 1 for a path that
is not ignored) or a malformed Git command, both of which remain real failures.

Opaque shells and other commands whose external effects cannot be reconciled
are not given an unconditional retry merely because they returned nonzero. An
HTTP conflict or another unknown external outcome retains its original failure;
the worker may submit `assignment_outcome: failed` with a concrete blocker, but
must not report a passed check. A repeat is allowed only after the receipt and
authorization establish that the exact command is safe and idempotent.

For runtime verification with the owner's pinned Cargo, Cortex can observe the
artifact from a literal locked, offline `cargo test` command targeting one
named package and either its library or one named integration test. Cargo's
build-only output identifies the selected artifact and whether it was reused.
Cortex checks that Cargo's default harness reports running the same artifact
and that its bytes and the observed checkout digest stayed stable across
the run. A Cargo-reused executable whose exact
same command and checkout previously built those bytes on a different source
digest triggers one retry in the existing verifier sandbox with a new private
target directory. The checkout digest includes dirty deliverable bytes even if HEAD
stays the same. The old result remains a diagnostic and the new result must
establish its own artifact and pass the usual review and verification checks.
This checks the observed checkout, including dirty tracked files. Custom runners
and artifacts outside the checkout's ordinary target or Cortex's private target
have unknown provenance. The ordinary command outcome remains in force for
unknown or unsupported provenance. External and ignored build inputs are not part
of the checkout digest.
The retry does not clean or alter the shared Cargo target.
Executable Bash receipts that overwrite a captured failure (`%n`, variable-expanded `printf -v`)
remain unverified on `result_submit`, while safe `echo`/`tail` wrappers retain status
propagation and exact-rerun coverage.
See [check closure](../features/orchestration/index.md#check-history-and-current-outcome).

The no-paid `native_desktop` test's `verification-command-stop-probe` stops a
runtime verifier, refuses a rerun after a source edit, and stops a fresh
execution of the original argv after restoring the source. It checks the
checkout digest and distinct command references and requires the second stop
to remain incomplete.

A writing execution worker that submits a failed assignment with an open, verified
failed check receives one repair opportunity in that attempt. Read-only workers retain the failure and
evidence for the coordinator, which schedules a writing repair or changes the
plan. A retry reply does not close the assignment. Ordinary repair plans carry
every unresolved final-verification argv into the next revision. Only an exact
later passing runtime receipt closes that argv, or an explicit removal through
`verification_submit` followed by an owner answer to a task-global question opened after the removal. A worker-local answer or ordinary retry never
waives the obligation. Automatic continuation follows stricter rules and never
waives a failed, missing, truncated or unobservable check.


## Bounded lifecycle model checks

Run the mandatory source check with
`scripts/cortex-xtask.sh test-fast --only lifecycle`. The unfiltered no-paid suite
includes it. [The step](../../scripts/check-lifecycle-release.sh) runs locked,
offline Rust tests in a private account and target under a shared 1,140 second
deadline. Every named test must run once, pass and agree with its harness
summary. Each custom harness must return success and print its exact result
once. Empty selections, missing features, duplicate results and timeouts fail
the step.

* The [transition kernel](../../crates/cortex-core/src/lifecycle/transition.rs)
  and its store adapters are checked against committed TLC outputs for
  [task transitions](spec/Lifecycle.tsv), [review scheduling](spec/ReviewTransition.tsv),
  [restart questions](spec/RestartTransition.tsv) and [command outcomes](spec/ReceiptTransition.tsv).
  Review replay covers both command order and supersession reasons. Restart
  checks include owner answers between two recoveries.
* Store and service cases require one review for the upgraded execution,
  preserve independent work, fence stale or partially answered questions and
  prohibit a second launch after duplicate recovery. A stored delivery pause
  must wait for the owner and relaunch once after the answer. Manual pauses
  and uncertain command effects retain their barriers.
* The five worker-question restart journeys use the test peer registry.
  Four require delivery of one exact answer each. The batch case checks two
  answers and one replacement across two service restarts.
  The command crash harness exercises dispatch,
  intent, process registration, settlement, response and confirmation using
  test-only observations. It verifies recovery through two restarts, including
  redelivery of the recorded response for the same request. Neither feature
  enters the packaged service.

The [release workflow](../../.github/workflows/workspace-desktop-release.yml)
also runs `timeout --kill-after=5 540 bash docs/project/spec/check.sh` before
the desktop build. It checks all four models and compares their exported
relations with the committed files. The [model guide](spec/README.md)
documents the pinned TLC tool, state bounds and weak fairness assumption.
The liveness check covers eventual settlement with bounded interruptions
and completion on the uninterrupted path. Offline Rust comparisons use the
reference relations without invoking Java or downloading anything. They do
not independently rerun the temporal proof.

For official and local Release builds, CI Dev builds and requested
`--check-installed` builds, the [builder](../../crates/cortex-xtask/src/driver/qualification.rs)
stages the source and container recipe in a private directory before running
the lifecycle check. It checks the staged copy with write permissions removed,
then verifies the input digest after the check and again after the container
build. A changed input, missing receipt, truncated result or duplicate test
selection fails qualification. The build manifest records `source_qualification`
with the input SHA-256 and a receipt bound to that build stamp.

In-app qualification runs the check within the sandboxed full suite. The
builder compares the staged inputs with the verified source manifest and
records its SHA-256 instead of running checkout code on the host.
Use the current pinned runner for that route. A source pass still requires the
separate [installed desktop real-input gate](#installed-desktop-real-input-gate)
for the exact archive.

## Docker verification in linked checkouts

The Docker preflight records daemon reachability. Before launching a test,
check the actual checkout's launcher and Compose files for fixed project,
container, image, volume and network names, published host ports, bind paths
and locks. A lock on a checkout-local file inode can differ between worktrees
even when the Compose project on the daemon is the same.

Linked worker commands, host commands bound to the worker checkout and live
verification expose `CORTEX_COMPOSE_PROJECT_NAME`, derived from the physical
checkout root. A compatible launcher can opt in using its project-name option,
or the caller can pass it explicitly to `docker compose --project-name` for a
new disposable stack. Use the same namespace for start, inspection and
cleanup. Isolate other resources separately. When the project requires a fixed
name, use an authorized isolated daemon or confirm exclusive access using a
lease that covers every caller. If the stack has a live or unknown owner,
leave it alone and continue independent verification. A Compose label is
neither an ownership lease nor a live status source.

## Targeted tests for a task

Workers run only the tests covering their change: the test files they added or
changed and the existing tests of the crates, contracts and documents they
touched, selected with the narrowest `cargo test` filter and a bounded timeout:

```
umask 022 && timeout --kill-after=5 600 ~/.cargo/bin/cargo test --locked --offline -p <crate> [--test <file>] [<name filter>]
```

The UI-free shared native client has a focused offline check:

```bash
umask 022
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-client-core
```

The native Slint crates (`workspace-slint-ui`, `cortex-workspace-slint-desktop`,
`cortex-workspace-slint-android`; ADR 0015 in `docs/cortex-workspace/adr/`)
build and test on the Linux host without a display, next to the Tauri clients:

```
umask 022 && timeout 900 ~/.cargo/bin/cargo build --locked --offline -p workspace-slint-ui -p cortex-workspace-slint-desktop -p cortex-workspace-slint-android
umask 022 && timeout 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui -p cortex-workspace-slint-desktop -p cortex-workspace-slint-android
```

The desktop crate also carries the screen-check harness (the `native_screen_check`
example, run through `scripts/native-screen-check.sh`; see the
[native Workspace dev loop](#native-workspace-dev-loop)). The `cargo test` command above
does not run it.

The design-system kit alone is checked with
`umask 022 && timeout --kill-after=5 1140 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui`;
its gallery captures run on a private Xvfb through
`crates/workspace-slint-ui/scripts/capture-gallery.sh` and need no paid run (see the
[native design system](../cortex-workspace/native-design-system.md#gallery-and-screenshots)).

Their tests run on Slint's testing backend and query the UI through `ElementHandle` by
accessible label. That API needs element ids in the generated code, which
`crates/workspace-slint-ui/build.rs` emits in every non-release profile; a release-profile
test run needs `SLINT_EMIT_DEBUG_INFO=1`. The Slint pins (`slint`, `slint-build`,
`i-slint-backend-testing`, `fontique` and the Android and D-Bus helpers) are checked by
`scripts/cortex-xtask.sh check-pins` (manifest exactness, `Cargo.lock` agreement and one
version for the whole `slint`/`i-slint-*` family) and by
`cargo test --locked --offline -p cortex-xtask pins`.

First use on a machine needs the network once: run `cargo fetch --locked` with network access
to fill the registry cache; every later `--locked --offline` build and test then works from
that cache. The build needs no `libfontconfig` development package (the `fontconfig-dlopen`
feature is enabled through the `fontique` dependency of `workspace-slint-ui`). The optional
`skia` feature of the desktop crate (`--features skia`) additionally downloads prebuilt
`skia-bindings` binaries during its build script and links `-lfreetype -lfontconfig`; without
the `-dev` packages, point the linker at private symlinks to the runtime libraries:
`cargo rustc --locked --offline -p cortex-workspace-slint-desktop --features skia --bin cortex-workspace-slint-desktop -- -L native=<dir with libfreetype.so and libfontconfig.so>`.

Changes to a shared contract include its cross-cutting checks: advertised tool
schemas and the Codex cheat sheet (`cargo test -p cortex-engine` and
`cargo test -p workspace-service --lib native_instructions`), profile and
instruction sources (`scripts/cortex-xtask.sh profiles check` and
`scripts/cortex-xtask.sh generate-instructions check`; `check-generated` runs
the contract, instruction and profile checks together) and package payload
(`scripts/cortex-xtask.sh package check` after stamping). Workers do not run the
whole suite: it belongs in `plan.verification`, which the runtime runs once after
review, through the bounded default runner (`scripts/cortex-xtask.sh test-fast`),
never an unbounded whole-workspace command.

## Five-minute Workspace Auto check

Run `scripts/test-auto-quick.sh /absolute/path/to/cortex-workspace.deb` on the machine with the release package installed. It compares the active service and installed desktop binaries with the archive, then runs checkout tests for store protection, linked-checkout writes, dependency installation, one-time administrative consent and a lost permission reply. It uses disposable projects and sends no model requests. The whole command shares a five-minute deadline. A timeout or failing test exits unsuccessfully. The full installed desktop gate and its clean-install and upgrade scenarios are recorded separately.

## Exact adapter qualification

Codex ACP 2.6.0 and Claude ACP 0.107.0 retain the outgoing ACP v1 contract.
Run the bounded registration, discovery and protocol checks without a model call:

```bash
umask 022 && timeout 1500 cargo test --locked --offline -p cortex-engine -p workspace-service
```

Installed-package checks skip explicitly when the named local distribution is
absent; a skip is not qualification. Exercise 2.6.0 and the retained 2.3.0 and 2.1.1
separately where the installed package is available. The real-adapter
initialization tests use empty isolated account directories and send no prompt.
None of these checks establishes paid CLI/desktop behavior or real inference
cancellation.
See the [engine evidence](../features/codex-engine/index.md#current-support-260-2026-11-16)
and [Claude evidence](../features/claude-engine/index.md#current-support-01070-2026-11-16).

## Model hint notice checks

Run the no-paid routing/notice and native fake-engine regressions:

```bash
umask 022 && timeout 900 cargo test --locked --offline -p cortex-core -p workspace-service
```

These exercise matching pins, real differences, explicit effort, unknown/conflicting
audit bindings, transaction rollback and repeated/recovered notifications. Wire
assertions use disposable fake engines, not paid native accounts. Neither notice
text nor a dispatch audit proves native live configuration. See
[notice semantics](../features/routing-and-fallback/index.md#ignored-model-hint-notices).

## Tool discovery and read batches

Run the changed-surface checks sequentially, not the entire suite:

```bash
umask 022 && timeout 900 cargo test --locked --offline -p cortex-engine
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --lib native_instructions
```

The read-API benchmark and the public-evidence fixture and live-assertion scripts
(`cortex_read_api_benchmark`, `cortex_read_api_fixture`, `cortex_qualification_assert`,
`cortex_inspect_task`) were Python, were removed on 2026-11-16 and have no
replacement. Real dispatch/stdio tests cover authority loss, schema parity,
preflight, per-item failure, bounds, deferred retrieval and conservative report
observations; they do not prove live model usage. Requested live CLI
qualification follows the Workspace route in
[read API scenarios](../features/tool-discovery-and-read-batch/index.md#live-cli-qualification).
Cancellation interleavings not established by bound events stay unverified.
Expected literal bytes, current effective schemas, receipt identity and explicit
completeness matter; a digest alone, preflight readiness or `COMPLETED` does not
prove API behavior. Missing/forged/wrong-owner/task/stale/replayed/truncated/
pending evidence blocks acceptance, and distinct valid repetitions are not replay.
No paid check is launched by these commands.

## Plan error recovery

Run this no-paid scenario in the checkout; every store it creates is
disposable, and it never starts an engine or replays an existing task:

```bash
umask 022 && timeout 900 cargo test --locked --offline -p cortex-core --test plan --test lifecycle
```

The Rust plan and lifecycle suites cover plan intake, atomic rollback and same-key exact
reconciliation. The former Python scenario also covered malformed/missing/unsupported
routing policy, typed error categories and concurrent identical submissions; those
cases were not re-verified in the Rust suites for this page. Fault injection is
test-only, never a live qualification procedure. It is not evidence of a historical failure's inner cause
or transaction disposition, nor of real-model recovery compliance.

## Development command verification

Focused default/provenance/gateway regressions are in the `workspace-service`, `cortex-engine` and `cortex-core` Rust test suites (`cargo test --locked --offline -p workspace-service -p cortex-engine -p cortex-core`), alongside permission, command-evidence, session recovery and store-format tests.
A test-only unjailed launch replacement covers real subprocess receipts and
cancellation, not real filesystem containment or Docker. Execute the real
Landlock cases where the kernel enables Landlock; a run without it remains
unverified containment. Docker qualification uses only disposable project and private XDG state
inputs and uniquely named disposable images/containers/volumes, never production
workloads, daemon reconfiguration, privileged containers or host-root bind probes.
Daemon-side path visibility, cleanup and identity must be observed separately.
Paid CLI/desktop checks still require an explicit owner request naming the mode.


## Native command namespace checks

The Rust brokered command/verification backend uses Landlock (`native_sandbox.rs`),
the Linux host mechanism for brokered commands and contained MCP servers. Its
focused real-fixture checks are:

```sh
cargo test --locked --offline -p workspace-service --lib native_sandbox native_command_live -- --nocapture
```

On a kernel without Landlock they assert explicit fail-closed preparation, rather
than ignoring the test; that outcome does not prove positive containment. Where
Landlock works, they exercise writes outside the scope refused, secret reads
refused in the read-only and Guarded profiles, the owner's real tool paths and
HOME visible, live store files unreadable and unwritable, a worktree path that
merely contains `.cortex` not classified as private, and every profile's write
scope. The positive-only incoming and desktop integration harnesses assert the
same production fail-closed path when Landlock is unavailable.

Where the shell has Landlock (Ubuntu enables it by default), require it explicitly:

```sh
umask 022 && CORTEX_REQUIRE_NAMESPACE_FIXTURES=1 timeout 1500 cargo test --locked --offline -p workspace-service -p workspace-protocol -p cortex-core -p cortex-engine
```

With that variable set, unavailable Landlock is a hard failure, not a skipped
positive check. A disposable-container Cargo runner that wrapped the test binaries
(`tests/workspace_support/run_native_sandbox_container.py` and its
`CORTEX_SANDBOX_TEST_IMAGE` image selection) was Python and has no replacement; the
workspace tests also run in the Docker builder image through
`build-deb --test-workspace` (see [packaging](packaging.md)). Privilege in a
container is not hostile-code isolation.

Focused native recovery/evidence checks are included in the same crate run:

```sh
cargo test --locked --offline -p workspace-service --lib recovery_tests
cargo test --locked --offline -p workspace-service --lib evidence_tests
cargo test --locked --offline -p cortex-core --lib evidence_policy_tests
cargo test --locked --offline -p cortex-core --lib worker_checks
cargo test --locked --offline -p cortex-core --test lifecycle_parity resolved_check_history_is_rederived_at_completion
```

The recovery fixtures really close/reopen their disposable stores, compare
before/after/diverged hashes, refuse aliases/legacy intents, and retain boot/PID/
start identities without signalling or relaunching a lost handle. The extended
native_sessions fake-client journey also injects an acknowledgement-transaction
failure after a real file replacement and checks exact no-replay reconciliation,
plus actual sandbox-command process identities and project-digest bindings.
The worker-check tables carry the check-history, correction,
retraction and evidence-strength cases. Real-store completion fixtures rederive
links and reject forged links, lost output and later failures; the service
fixture reopens a refused failure and proves it cannot be omitted.
The native_desktop executable additionally kills and restarts the actual service
binary mid-brokered-command, with isolated HOME/XDG and disposable projects. It
checks continued execution, completion while the service is offline, a recovered
owner stop, and supervisor loss. Exact command/output identities, binary output
beyond the inline limit, nonzero exit status, hash/size, one receipt after another
restart and a single launch marker are asserted. A lost supervisor retains an
unknown outcome and refuses a stop rather than signalling its old PID; once its
recorded payload process group is empty its receipt is settled as
`outcome_not_recorded`, never as a success. Each command restart case also
requires a successful SIGTERM shutdown within five seconds. Background merge
refreshes and exit rechecks leave the owner-control queue when shutdown begins,
so the service can join their jobs while it holds that lock. Run just
these cases with real namespaces (see above) with:

```sh
umask 022 && CORTEX_REQUIRE_NAMESPACE_FIXTURES=1 timeout 1500 cargo test --locked --offline -p workspace-service --test native_desktop -- command-restart-probe
```

The worker-question restart journeys kill and restart the real service.
Each single-question journey requires one exact answer at the replacement
worker and one corresponding resumed settlement. The SIGTERM journey serves
as the control for the SIGKILL journeys. No host condition turns a missing
delivery into a pass.

The `question-batch` journey records the first of two answers through the
lifecycle API and kills the service with SIGKILL. After recovery,
`decisions.list` must show that answer and the other original question still
pending, with no replacement yet. The journey submits the remaining answer
through `decisions.answer` and waits for the replacement to commit its result
and settle the original wait. A second SIGKILL and restart must preserve both
answers and the completed node. The task must finish with just one replacement
and one continuation of the original wait.

*Boundary.* The production recovery fence counts every engine-like process of the
user on the machine and is not changed by tests. These journeys do not depend on a
private PID namespace (its support inside the verifier's own confinement cannot be
observed) and do not filter the shared process table either. Instead each journey owns a
*peer registry*: a file in its fixture in which every real peer the journey launches (the
engine peers the restarted service's predecessor started, each registering its own exact
identity before it does anything) or spawns (the held peer below) records one
`<pid> <start>` line, `start` being `/proc/<pid>/stat` field 22. The journey starts the
service with `CORTEX_RESTART_PEER_REGISTRY=<file>`. A service built with the test-only
`restart-census` feature then takes its recovery-fence candidates from that file alone,
at both the startup decision and the running-service recheck: membership is established
from the registry before any file of a process is read, so the process table is never
listed and an unregistered process (readable or not) can neither hold nor clear a
decision. Each registered identity then meets the production rules unchanged (user,
engine-like command line, working directory in the project; an unreadable stat, command
line or working directory still holds the decision; a pid whose start identity changed was
reused and is not the peer; an exited peer is not a candidate), through the same scan,
assessment, recovery, delivery and settlement code. A missing, unreadable or malformed
registry holds the decision, and a set variable is never ignored. The log line says
`view=registry`; shipped builds neither enable the feature nor read the variable. The
registry file outlives the service, so the restarted service reads the same record. The
`test-fast` cargo step passes `--features workspace-service/restart-census` and sets
`CORTEX_REQUIRE_RESTART_JOURNEYS=1`; a focused run needs `--features restart-census`.
Without the feature the ordinary `native_desktop` run still works: it runs everything
else and prints `NOT RUN: restart journey ...` for each of these five (never a pass), the
explicit probes below exit 2 before anything starts, and with
`CORTEX_REQUIRE_RESTART_JOURNEYS` set the run fails at once, so a gate cannot go green
without them. The optional container test run (`packaging/container/build.sh ... test`)
passes the feature as well. Each journey asserts that every decision it logged has
`view=registry` and that every process any decision named is a peer the journey
registered, so nothing outside the journey took part in the result. The opaque
working-directory and command-line predicates are tested separately against synthetic
process tables (scratch files, no real process), including an excluded neighbor whose
every file is unreadable: it holds both decisions in a whole-table scan and neither of
them once the registry names nobody (`native_recovery` unit tests, and one re-check test
in `native_controls`).

Run them with `worker-question-restart-probe` (every journey, including the hold case
`question-fence`) or `worker-question-restart-probe=<journey>` for exactly one of
`question`, `question-batch`, `question-term`, `question-delayed-exit`, `question-fence`.
An empty or unknown name exits 2 before anything starts, and the summary names only
what ran. `question-fence` holds one real,
readable, engine-like peer of the fixture checkout (its command line names `codex-acp`,
its working directory is the project root; nothing is hidden and no opaque host process
is launched) through the restart and registers it by its exact identity. It is under a
cleanup guard from spawn, is ready only when its live child has that command line and
working directory (within 10 seconds), and is checked for exit while it is waited for.
The test requires the startup decision and a running-service recheck to name that exact
process (pid with start identity, reason `cwd_in_project`) in the service log, no
replacement and no delivery while it holds, and then releases only that peer and requires
one exact answer and one settlement. The blocker is spawned and registered before the
owned pre-restart registry is frozen, so it is one of the owned peers every wait of the
journey looks at. Its release is confirmed only by reaping the child and then reading its
exact identity `departed`; when it is not (the child could not be collected in time,
collecting it failed, there was no child, or the reaped identity does not read `departed`)
the failure is a `deadline` named `owned_blocker_release_unreaped`,
`owned_blocker_release_reap_failed`, `owned_blocker_release_no_child` or
`owned_blocker_release_not_departed`, with a `look` at that exact pid and registered start
from the one look taken after the reap, raised while the peer is still the owned blocker.
A release with no child of its own does not remove the peer's gate (there is nothing to
end), so a hand-detached child, kept by a kill-and-reap guard, is still alive for the
checked look in every scheduling order.
The delayed-exit journey requires a decision to name
one of its held old peers. The selectable negative control
`worker-question-restart-probe=question-fence-held` never releases the blocker and must
exit nonzero; it is never part of the run-all mode.
`restart-expected-failures-probe` asserts the expected failures itself, so no shell
inversion is needed: empty and unknown selectors exit 2 with no output; the negative
control exits 101 and is accepted only when its failure is the `answered_delivery`
deadline, reached after both fences were witnessed (the summary counts a startup and a
recheck fence and the `holder` record carries `seen=startup_fenced+recheck_fenced`) with
the owned blocker still alive, tied to one pid and start identity, and with the stalled
wait's own final `look` at that exact pid and registered start reading `alive`/`match`,
a record apart from the `holder` a decision named; the same output with the precondition
wait's label (`owned_blocker_not_named`), without the recheck fence, without that final
look or without the holder record is refused as a lookalike; and the runtime's excerpt
keeps both the holder and the look.

Every restart journey runs under one bounded runner that the focused selector and the
default run (the `cargo` step of `test-fast`) share, with an enclosing limit of 60 s
(120 s for `question-fence`). Every journey wait ends 8 seconds before that limit, and
the enclosing timeout reports the same records before the journey's fixture is torn down,
so a stall reports itself in the gate that actually runs. The waits that can stall (the
question and the restart signals, the delivery of the answer, the service becoming
reachable and the project activating after the restart, the held old peers exiting once
their gate is removed, the owned blocker being named, every service RPC of the journey
such as `decisions.list` and `decisions.answer`, and the `stale_version` retry of the
answer) each panic through the same diagnostic, labelled by what stalled. The limits
are not extended: nothing here lengthens the `cargo` step. `restart-expected-failures-probe`
also runs the entry the default run uses (`restart-default-entry-probe`) against a service
stand-in that never answers and one that answers `stale_version` for ever, and requires
each to exit 101 within the journey limit with the `deadline` record naming the stalled
wait (`rpc_workspace_unanswered`, `decisions_answer_stale_version`) and the summary and
snapshot records.

*Failure records and what is retained.* A stalled journey prints ordinary stderr
lines in the form `restart-failure: <kind> <key>=<value> ...`. Each record kind is parsed
into its typed fields and then canonically reserialized; this validation, not a character
alphabet, is the safeguard against retaining untrusted text. Invalid or hostile records
are counted, not copied. The records describe, among other facts, the stalled `deadline`,
a `summary` (or `no_decision`/`log_unreadable`), the latest fence's membership (`fence`),
the waiting journey's own final `look`s at its owned old peers, holder evidence, overflow
and the deadline snapshot. A holder record identifies a process and decision reason, including
the decision(s) that named it. For registered peers, `start` is the observed start
identity, or `start=unobserved` when it could not be read; `registered` separately
retains the registry's expected start. Registered-stat failures remain distinct as
`stat_unreadable` and `stat_unparseable`. The `now` field is `alive` only when the
process stat is readable and its start identity matches, `departed` only with evidence
of exit, zombie state or identity mismatch, and `unknown` when the stat is unreadable or
unparseable.

At most five distinct holders are listed (identity is pid, start, registered start and
reason), so the slots go first to the holders named by the latest fencing decision (the
last `outcome=fenced` decision, even when a clear one follows it) in identity order, and
only then to holders of earlier decisions in identity order. A fencing decision that named
nobody reserves nothing and no holder is rebuilt from older lines; a holder without a
numeric pid takes no slot. Whatever does not fit is counted in the `overflow` record
(`not_listed` and `not_named`), never listed. The render shares one budget of 12 records,
so the capture never has to drop one: `deadline`, the decision `summary`, `fence`, the
final `look`s, then the holders and `overflow`, then the snapshot header and its peers; the
holders and the snapshot's peers take the room the earlier records leave.

*Latest-fence membership.* The `fence` record states which holders the latest recorded
fencing decision itself named, apart from what any wait observed: `state=none` when no
fencing decision was logged, otherwise `state=fenced`, its `last=<kind>:fenced@<at>`,
`named` (holders in the decision's own list), `more` (counted but not named) and `after`
(decisions logged since, so a later clear is explicit: `after=1` with `last=...:clear@...`
in the summary). A holder that the decision's list named carries `latest=yes`; one that
does not is history. `named=0` is an explicit empty fence, and `named` greater than the
`latest=yes` holders listed is an explicit omission or overflow. Nothing is reconstructed
from earlier decisions: the same history with a latest fence naming A alone and one naming
A and B differs in `fence` and in B's `latest` marker.

*Owned old peers and their final looks.* The restart journeys that register peers freeze
the exact owned pre-restart registry after the old service is gone and before the restarted
one can register a replacement. Only a peer whose departure is already confirmed is left
out; an `unknown` or `alive` peer is owed a confirmed departure, whoever else is known
alive, and a separate positive `alive` look qualifies the delayed-exit fixture. Every poll of
the restart signal and answered-delivery waits and the post-release exit wait looks at the
set and saves what it saw; a satisfied wait discards it, and a deadline reports the saved
looks of its last failed poll, never a later resample, as `look` records: numeric `pid`, the
`registered` start (or `unknown` when it is not a number) and a `now`/`why` pair that must be
one the classifier gives (`alive`/`match`; `departed` with `no_process`, `zombie` or
`start_mismatch`; `unknown` with `stat_unreadable`, `stat_unparseable`,
`registered_unparseable` or `pid_mismatch`). Any other pair, a zero or oversize pid or a
non-numeric start is dropped, never relabelled. A registered start is a number only when it
is a decimal that fits a `u64`, through one conversion shared by the classifier, the look
records and the holder records: an all-digit start above `u64::MAX` (for example
`18446744073709551616`) is an unknown identity, so its peer keeps its pid in a look that
reads `registered=unknown now=unknown why=registered_unparseable` (never a departure) and a
holder with such a start is listed as `start=unobserved`. A look is evidence of the wait, not of the
gate: being alive is not holding it, and a peer in no fencing decision still has its look.
At most three looks are listed (peers that did not confirmably leave first) and the rest are
counted as `not_looked` in `overflow`.

A failing `test-fast` run has a capture stage and a final excerpt. Capture scans the full
stdout and stderr streams (not just the stored raw prefix), retains up to 12 distinct
valid typed records and counts omitted or rejected marked lines. When more arrive than fit,
the records are kept by priority, not only by arrival: the decision-bound ones (`deadline`,
`summary`, `fence`, `look`, `no_decision`, `log_unreadable`) first, then the holders marked
`latest=yes`, then the holders of earlier decisions, then `overflow` and `snapshot`; a more
important newcomer displaces the newest of the least important kept records, records of one
priority keep the first to arrive, exact duplicates cost nothing, and every loss is counted.
The excerpt applies the same order inside its line and character budgets and lists what it
keeps in arrival order. On the priority-enabled
test-fast path, raw marker lines are never copied from ordinary output into the final
excerpt, including lines selected as panic context; restart evidence appears only as
canonical records reserialized from typed values. The excerpt puts the cargo stage
record first, followed by restart records within their 12-line and character budgets,
then other matching output. If either capture or excerpt omits or rejects records, the
excerpt reserves a line and character space for one merged `excerpt_overflow dropped=N
rejected=M` note; its counts sum losses and rejections across both layers. The final
excerpt does not include a separate capture-overflow note. Ordinary output excerpts
without priority capture remain byte-identical to their prior behavior; commands run
outside `test-fast` retain only ordinary output. The excerpt consumer also ignores
passing `... ok` test lines so their names cannot crowd failures out.
A sandbox startup line (`bwrap: ...`) counts as a failure line. When a failed command
wrote stderr but no line matched any failure mark, the diagnostics keep a fallback: the
last eight non-empty stderr lines, each cut to 300 characters within the 4,000-character
bound, with control characters removed, absolute paths and long token-like words masked
and the value of secret-named `NAME=value` assignments replaced. The entry stays bound to
the failed check's argv and exit code and to its own retained receipt, so the recovery
packet never shows only a generic nonzero exit for a command that explained itself on stderr.
`restart_census.rs` exercises the real validator and excerpt, including holder state,
distinct startup/recheck stat reasons, the latest fence's holder surviving five older
identities and overflow, the fence membership (none, empty, overflow, a later clear, and the
same history with a latest fence naming A against A and B), the final looks and every
verdict pair the classifier can and cannot give, the budget under pressure, and noisy or
hostile input. `native_effects` runs the real capture and `cortex-core` the real excerpt
over a contention case (history first, decision-bound records last), and `native_desktop`
runs the owned-set construction (an unknown peer beside a known-alive one that departs), the
real release predicate and wait, the saved looks against a later resample, the real
census entry point, the release of an owned blocker that is not a confirmed reap (the
exact pid, registered start and post-reap look reaching the capture validator and the
excerpt), and an oversized registered start beside a known live peer and one that fits.
`test-fast --only` and `--skip` refuse an empty step list, and an empty selection after
both filters (for example `--only cargo --skip cargo`) is an error outside `--list`.

These are not exhaustive crash-phase/disk-pressure, outside-command descendant
settlement or engine-session recovery gates.

Run formatting (`cargo fmt --all --check`), package stamping, profile generation and tests sequentially.
These checks do not qualify a desktop archive, live models, engine-jail parity
or the complete Rust migration.

## Terminal resource regressions

Planning-wait regressions use real disposable Git worktrees. The core
`cancelled_rebound_checkpoint` case keeps a cancelled checkpoint copy separately
while a completed transfer waits for another writer, then verifies transfer
after that writer releases. The core `held_plan` cases cover repeated rechecks,
continuation and consultation budgets, copy reappearance, and owner/revision
fencing. They also verify that lost accepted work stays visible in the fresh
coordinator capsule after settlement. The service `held_plan_driver` case submits
a plan through the normal
core route and verifies that the driver selects no model while held and resumes
once after settlement. These are no-paid tests; their route provider refuses
before any engine launch.

The coordinator interruption restart regression closes and reopens its store
between recovery admissions. It verifies an unknown write is retained through
the cooldown and delivered for re-verification, that the scoped diagnosis
resumes planning exactly once without an owner question, and that diagnosis
alone does not reset the interruption history. Batch admission compares each
member's argument schema with its direct tool; report-reading guidance is a
branch annotation and cannot change those fields.

The failed-start refill regression uses real fake-ACP subprocesses and a
database trigger that refuses to mark a timed-out provision terminated before
its exact attempt-ending cause is visible. It checks the retry's classification,
sibling liveness and that the sibling command is never signalled. This exposes
the settlement race deterministically rather than relying on scheduler timing.

The rebuildable runtime read-projection cases verify event watermark
invalidation, event-log fallback and removal after task deletion. The native
owner-controls regression
`worker_rows_sql_materializes_and_preextracts_runtime_event_fields` checks that
the worker roster materializes its event source once while preserving exact
assignment and attempt binding. The hot/cold task-options implementation still
requires a storage regression that verifies complete reads preserve attachments,
hot reads exclude them and legacy/read-only stores are not modified. These
checks are deterministic and do not open an owner Release store.

The [projection tests](../../crates/cortex-core/src/read_model.rs) cover
missing rows, gaps between events, incomplete schema, a mismatched continuation
payload and repair of a completion ID even when the watermark is current.
The bounded SQL-counter test is
`snapshot_is_bounded_and_has_no_operation_details` in
`crates/cortex-core/src/store/telemetry.rs`. The counter is enabled only when
`CORTEX_SQL_TELEMETRY` is set before store use; `store::telemetry::snapshot()`
must remain aggregate-only. A telemetry-disabled run is not evidence that the
database had no waits or slow statements.

The Rust `workspace-service` and `cortex-engine` suites use disposable stores and real
local fake ACP subprocesses to check terminal/error/disconnect teardown, another task's
writer acquisition, repeated cleanup, partial launch quarantine, unknown identity and
surviving group descendants (for example `cargo test -p workspace-service --test
terminal`). They do not qualify paid engine behavior or a host's rendered chat
lifecycle. Existing transport, recovery, completion and usage-settlement tests cover
adjacent EOF/SIGTERM, cancellation and transaction boundaries.

## No-paid default test suite

```
scripts/cortex-xtask.sh test-fast
```

- The runner is the Rust `cortex-xtask test-fast` command. It runs its steps one at
  a time, never in parallel, in the same checkout, each under GNU
  `timeout --kill-after=5`: `build` (900 s: `cargo build --locked --offline -p
  cortex-owner-tools -p workspace-service`), `cargo` (1140 s, about 790 s of
  test binaries on an idle host, see [the test matrix](test-matrix.md#the-non-paid-default-command): the
  headless crates `workspace-protocol`, `cortex-core`, `cortex-engine`,
  `workspace-service`, `cortex-owner-tools` and `cortex-xtask`),
  `desktop` (1140 s: `cortex-workspace-desktop --no-default-features`), `remote`
  (1140 s: `workspace-remote`, `workspace-client` and `cortex-workspace-android`), `ui`,
  `desktop-ui` and `phone-ui` (Vitest with `--testTimeout=60000`, 600 s each),
  then [`lifecycle`](#bounded-lifecycle-model-checks) (1140 s).
- `--list` prints the steps without running them; `--only NAMES` and `--skip NAMES`
  select steps by name (comma-separated; an unknown name fails). Every nonzero exit
  propagates.
- The runner points `HOME` and `XDG_CONFIG_HOME`/`XDG_STATE_HOME`/`XDG_CACHE_HOME` at a
  fresh private scratch directory outside Git, keeps `CARGO_HOME`/`RUSTUP_HOME`, runs
  cargo `--locked --offline`, sets `CORTEX_WORKSPACE_CHANNEL=dev` and removes
  `CORTEX_WORKSPACE_RELEASE_AUTHORIZED`. It never installs dependencies.
- A missing prerequisite (`cargo`, `npm`/`npx`, installed `node_modules` in a step's
  directory, GNU `timeout`) is an explicit failure with exit 2, never a skip: run
  `npm ci` in the named directory first. See
  [the default command](test-matrix.md#the-non-paid-default-command).
- `HOME` and `TMPDIR` of the invoking shell must lie outside every git repository
  (ancestors included), or storage guards produce false failures. The orchestration
  runtime points `TMPDIR` of every command at a directory inside the checkout's own
  `.tmp` (it never uses the system `/tmp`), which is inside Git: `test-fast` detects
  that and gives its steps a scratch `tmp` directory next to their scratch account in the
  first qualifying directory of `CORTEX_TEST_SCRATCH`, `$XDG_CACHE_HOME/cortex-scratch` and
  `~/.cache/cortex-scratch` (writable, outside every Git work tree). The owner-storage guards
  ignore a `.cortex` or `.cortex-dev` marker at an ancestor when the path continues through that
  ancestor's top-level `.tmp` or its `.cache/cortex-scratch`, so a home directory that is itself
  a Cortex project still works; a `.git` marker always counts. When no candidate qualifies the
  runtime's `.tmp` scratch is kept (suites that need a folder in no Git repository then fail). Through
  `scripts/cortex-xtask.sh` or `scripts/with-build-storage.sh` a configured `cortex.buildMount`
  supplies a `TMPDIR` that qualifies when no ancestor of the mount holds a marker. `scripts/web-dev.sh` and the test scripts do the same through
  `outside_git_scratch` in `scripts/project-tmp.sh`. A direct `cargo test` run needs the
  same: `export TMPDIR=$(. scripts/project-tmp.sh; outside_git_scratch cortex-test)`.
- Nothing in this suite can reach a paid engine (see
  `docs/project/test-matrix.md`): the suites use a fresh temporary
  `HOME`/`XDG_CONFIG_HOME`/`XDG_STATE_HOME` with no connections configured.
- Test totals vary with the checkout; retain the exact counts, skips and exit code
  from each run rather than treating a historical count as current. Platform guards
  (user namespaces, `tmux` presence) are not the sole coverage of any mandatory case.
  The earlier Python-era timing and count observations were removed with that suite;
  no Rust-era whole-suite timing has been recorded for this page.

## Running the suite inside a runtime sandbox

For an individual supervised read-only worker command, Cargo writes both build
and target output to `$TMPDIR/target`. In an existing checkout,
`scripts/with-build-storage.sh` preserves this private target and skips the
shared mount. The supervisor cleans up the output after each command. Run
checks that depend on the same private build in one command. The separate
`--worktree` route still requires the configured mount.

The runtime's final verifier allows 20 minutes of child execution and retains up to
1 MiB per stream for each command. The aggregate suite's sequential deadlines exceed
that budget. For full default-suite coverage, use `scripts/cortex-xtask.sh test-fast
--list` to enumerate steps (this does not run tests), then declare independent
verifier commands using `--only`. Keep the generated order: one command each for
`build`, `cargo`, `desktop`, `remote`, `ui`, `desktop-ui`, `phone-ui` and `lifecycle`. For example:

```text
["scripts/cortex-xtask.sh", "test-fast", "--only", "build"]
["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"]
```

Use comma-separated names for a group; cover each listed step exactly once, leaving
room for `check-generated` and `package check` within the 16-command plan limit. Keep all commands sequential, in the same checkout, with `build`
before suites that launch a service binary. Use the same Cargo target directory
for every command. With no nonempty `CARGO_TARGET_DIR` override,
`scripts/cortex-xtask.sh` uses a target keyed by the physical checkout on the
configured `cortex.buildMount`, or the checkout's `target/` without a mount.
The mount setting and package store remain shared by linked worktrees; Cargo
intermediates do not. Direct `cargo test` through `scripts/with-build-storage.sh`
uses these intermediates and retires its private final executable output. Its
`--worktree` mode also keeps the disposable checkout's intermediates private.
Do not point explicit `CARGO_TARGET_DIR` or `CARGO_BUILD_BUILD_DIR` overrides at
output from another checkout. Confirm that the target directory exists before
verification so the sandbox can preserve build artifacts between commands.

The `cargo`, `desktop` and `remote` steps receive that target's
`debug/workspace-service` as `WORKSPACE_TEST_SERVICE_BINARY`. A successful
`build` saves its exact service as `.cortex-test-service/workspace-service` and
writes its SHA-256 to `.cortex-test-service.sha256`, both in the same target
directory. Cargo tests may replace the debug binary without changing the saved
copy. The `ui` step selects the preserved file and passes the recorded digest
to the fixture, which checks the file's SHA-256 and confirms that the launched
PID's `/proc/<pid>/exe` resolves to that file. For ordered verification,
require the `native-machine: service exe=workspace-service sha256=...` line in
the UI receipt to match `test-fast: built service sha256=...` in the current
build receipt. Only a missing record permits the standalone UI debug-binary
fallback, which does not qualify as ordered verification or attest the current
revision. An unreadable or invalid record, missing copy, or digest or live
executable identity mismatch fails closed. See the
[test matrix](test-matrix.md#the-non-paid-default-command).

Install the locked dependencies in each Node step directory and
confirm that `timeout --version` resolves to GNU coreutils on the verifier's
owner tool search path (some distributions expose GNU as `gnutimeout` while
`timeout` resolves to uutils). Do not substitute shortened or redirected output
for complete receipts. A namespace, time, output, or prerequisite failure still
blocks acceptance. The grouped budget requires a runtime built with that budget;
editing a checkout does not change an already-running verifier.

For a package with a conventional TypeScript `dist` output, the runtime can retry
a witnessed emit denial of exactly `npm run build` or `npm --prefix DIR run build`
with the same argv and a private copy. The executable regression uses real npm,
TypeScript and a dependency installed in the linked worktree fixture’s `node_modules`.

```bash
umask 022
timeout --kill-after=5 1140 scripts/with-build-storage.sh ~/.cargo/bin/cargo test --locked --offline -p workspace-service --lib \
  native_effects::tests::verifier_npm_build_isolates_dist_after_live_emit_denial -- --ignored --exact
```

Outside the runtime, `scripts/cortex-xtask.sh test-fast` remains the standalone
bounded owner command, with the same prerequisites. A standalone result does not
replace exact reviewed runtime receipts.

Lifecycle tests replace only verification launch preparation with a test-only
runner: literal commands still execute, and production retains output, exit status,
cancellation and revision checks. Git-context tests likewise use a real fixed git
command without a nested sandbox. There is no production environment flag or
unsandboxed fallback.

Real containment tests need a user namespace. A run in an environment that cannot
create one (a nested sandbox) asserts explicit fail-closed preparation instead; set
`CORTEX_REQUIRE_NAMESPACE_FIXTURES=1` on a host that has unprivileged namespaces to
run the positive journeys. A nested run is not containment qualification. Do not
change host AppArmor or sysctl policy to make lifecycle tests pass.

## Exact named Rust regression

```bash
bash scripts/check-named-rust-tests.sh task_access_board_readback_uses_the_bound_access_journal
```

The runner uses pinned Cargo, locked offline dependencies and GNU `timeout`.
It runs the exact `workspace-service` library test under
`native_owner_controls::tests`, with the checkout's default build cache or a
supervisor's private target. A successful Cargo exit with no matching test
fails the runner. Retain the named passing test and the one-test summary in
the same receipt.

## Discovering project release checks

In a registered Workspace project, Project Settings can propose a CI policy
from the tracked files on the current Git branch. The proposal lists
release-related references in project documentation and static job and
artifact declarations in GitHub Actions workflows. Each source has a
path and a SHA-256. Expressions, matrix expansion, reusable jobs and unsupported
CI providers block approval when the configuration cannot be observed completely.
Discovered documentation references require a separate explicit acknowledgement
to approve a CI-only policy that leaves those conditions outside Cortex's check.

Approve the displayed revision once. Reuse the approved policy for a release
task by selecting the project CI option in New task with Project folder as
the checkout. A change in the branch, origin, tracked rule or workflow sources,
or observed GitHub repository and workflow identities requires a fresh approval.
Existing release tasks keep their approved identity and are blocked when it
becomes stale. Returning to previously approved rules requires a fresh
confirmation against the current approval. That confirmation does not
reactivate older task bindings. Ordinary tasks and the Cortex desktop package
checks keep their existing verification paths.

Observe CI from the task's Conversation after the release commit is available on
the approved GitHub branch. Cortex compares the raw checkout contents and index
with the exact commit and looks up completed GitHub Actions push runs, their
attempts, named jobs and any required Actions archive metadata. An Actions
archive digest identifies the whole archive. Pending, failed, stale, ambiguous,
incomplete or unavailable checks block qualification.

The same owner controls are available through the channel's local
`workspace-service` binary. Use `project-release show` for the approved policy
and whether its local sources changed. Project and task IDs are Workspace IDs.

```bash
workspace-service project-release propose "$project"
workspace-service project-release show "$project"
workspace-service project-release approve "$project" "$revision"
workspace-service project-release run "$project" "$task"
workspace-service project-release status "$project" "$task"
```

Pass `--acknowledge-unmapped-rules` to `approve` only after reviewing and
explicitly accepting a CI-only policy with those documentation references still
unmapped. These controls use the channel's same-user local socket and query
GitHub through the installed `gh` authentication. Observation sends no model
requests and performs no GitHub mutations.

## Release-grade run

For a release-grade run, verify in a throwaway clone rather than the working
checkout:

```
git clone --no-hardlinks
```

then overlay the working diff, stamp there, and run the no-paid suite above.
The stamp must reproduce byte-identically in the real checkout.


## In-app desktop package qualification

The task-creation form no longer asks the owner to choose a **Release
verification** level. During planning the coordinator records the first Dev or
release designation when the work requires desktop package qualification. It
asks the owner only if the level is unclear. Ordinary tasks carry no
designation. Existing designations are not changed by the coordinator. The
supported profile is the Cortex Workspace desktop Debian package configuration
(`cortex_desktop_deb_v1`); designated tasks show a **Release verification** card.

When the designated execution reaches reconciliation, the local owner invokes
`releaseQualification.run` for that execution, with its current source digest
and channel. The invocation pins the trusted runner, fake engine and previous
archive by path and SHA-256. The runtime verifies and uses private copies of
those inputs.

The shipped service executable also provides the local owner client. Supply the
socket for the intended channel and the project and work identifiers from
the sidebar. Use `status` to read the current digest and `run` to authorize
the checks for that source. The input file names the trusted runner, fake
peer and previous archive, each with its absolute path and SHA-256.

```bash
workspace-service release-qualification status "$socket" "$project" "$task"
workspace-service release-qualification run "$socket" "$project" "$task" "$request_id" inputs.json
workspace-service release-qualification artifact "$socket" "$project" "$task"
workspace-service release-qualification log "$socket" "$project" "$task" "$log_id"
```

Run `workspace-service release-qualification --help` for the input fields.
After a connection loss, check status before authorizing a new run. For the
current source and owner binding, status retains each failed command’s exit code
and bounded `test-fast` stage records. A Rust failure can include the reported
test name, or the executable name when Cargo identifies only a harness. The
private log for that run contains the structured failure details. Open it from
the local Desktop failure card, or pass the `logRef.id` from status as
`log_id` to the owner CLI. Earlier
records can have just the stage and exit code.

The runtime runs `package check`, `check-generated`, `check-pins` and
`test-fast` sequentially. A host-configured runner uses a private build root
to build a fresh archive from the observed source checkout, then runs the
[installed desktop real-input gate](#installed-desktop-real-input-gate) for that
archive. The installed result must bind the same channel, candidate, previous
archive, pinned test harness and no-paid fake engine. Clean-install and upgrade
checks must pass on both X11 and Wayland. The runtime rechecks the source
observation between stages and before completion.

Conversation shows the source digest, package SHA-256 and each check’s
outcome, including the fresh archive build. Missing, failed, incomplete, stale
or ambiguous evidence blocks qualification and certified completion. A changed
source, plan revision or owner binding invalidates the earlier observation. A result summary or a copied log cannot supply release
evidence. The in-app Release selection tests a local production-channel
`.local` build, without publishing a GitHub release. This scope covers neither
an arbitrary imported archive nor Android or paid model qualification.

## Package stamping

```
scripts/cortex-xtask.sh package stamp
scripts/cortex-xtask.sh package check
```

Run `stamp` after any package payload edit, before release-sensitive checks, to
regenerate the complete content hash; `check` validates the stamp. `runtime-payload
list` prints the exact shipped runtime file set (no Python, no `src/`).

## Generation checks

```
scripts/cortex-xtask.sh profiles check
scripts/cortex-xtask.sh profiles write
scripts/cortex-xtask.sh generate-instructions check
scripts/cortex-xtask.sh generate-contract check
scripts/cortex-xtask.sh check-generated
```

`profiles check` is the source-only verification: it fails if the generated worker
skills or profiles differ from their `agent-sources/`, and it verifies exactly the five canonical profiles.
`write` regenerates the derived files. `generate-instructions` covers the native
instruction data derived from `skills/`, `generate-contract` the Workspace wire
contract (schema `crates/workspace-protocol/schema/workspace.json`), and
`check-generated` runs all three checks. Each takes one positional action, `check` or
`write`; `check` never writes. Keep the five base profiles and shared report protocol. Retained role identities
resolve to these bases while preserving their access and evidence. `scripts/cortex-xtask.sh check-pins`
verifies the reviewed Rust/CLI dependency pins without a build or network.

## Sequencing

Run package, profile-generation and test checks sequentially in the same
checkout. Use the smallest meaningful tests first. Install each Node package's locked dependencies (`npm --prefix PACKAGE ci`) before its
checks. The Node scripts require a Node version supporting
`--experimental-strip-types`.

## Diagnostics (no model call)

`scripts/cortex-xtask.sh prerequisite-probe` prints a read-only inventory of the
native-build prerequisites (inventory only, never an install). The Python
diagnostics report (`cortex_diagnose`) was removed without replacement. The
read-only `cortex-owner-tools task-timings` reader reports a task's timings from a
project store without a model call. For final-default propagation and bound lifecycle metadata, use
the Rust lifecycle and `cortex-owner-tools` suites; they use a fake downstream
subprocess and do not prove paid host behavior.

## Setup status (read-only)

```
scripts/cortex-owner-tools.sh status
```

`status` prints one JSON document (sorted keys); a refusal prints `error: ...` on
stderr and exits 1. The setup commands are `status`, `init-storage`,
`validate-connection --connection ID`, `add-connection --engine ENGINE`
(native-account registration only; API-key and install-record options are refused),
`install-engine --engine ENGINE`,
`add-opencode-connection [--binary PATH] [--name NAME]`, `refresh-catalog [--workspace PROJECT]` and
`pin-route --connection ID --model MODEL`; all but `status` write owner configuration, so
run only the read-only `status` against an owner's real roots.

## Qualification evidence limits

A route assertion passes only with an exact task/current-owner binding and one
unambiguous provisioning, assignment, engine-session and native-confirmation
chain; missing, mismatched, superseded or replayed confirmation evidence fails.
A retained-output expectation establishes complete, uniquely bound execution
and output metadata, including success and non-truncation, but it does not read
or verify the retained body's bytes. Steering continuation remains pending until
the exact steering capture and same-attempt progress or terminal evidence appear;
an unchanged snapshot or a store-only observation does not prove a host
cancel-then-prompt transition. No-paid fixtures and tests are not live engine or
rendered Desktop evidence.

## Paid live verification on request

Default automated verification is no-paid. The standing exception is one short
light-model standalone Workspace Dev desktop scenario per Cortex code-changing
task (see [the desktop procedure](#standalone-cortex-workspace-desktop)).
For all other paid live checks, require an explicit owner request for the current
work naming the mode (`cli` or `desktop`) and surface. Record an approval
reference naming that request. Otherwise, report each applicable live check as
not run with the blocker "paid live check not requested by the owner".
Authorization is not transferable between surfaces or modes. Use only the
owner-selected engine/model route supported by current settings and observed
host/catalog capabilities; do not substitute or automatically escalate. Heavy models remain prohibited in routine live
qualification. Use existing production native accounts, check native login
status without printing credentials, and do not copy credentials, create test
accounts or log in.

### Paid checks

Paid live checks need an explicit owner request naming the mode and surface, and an
approval reference naming that request.

The default automated suite remains no-paid. A probe or GUI observation supports
only the exact surface it exercises.

The Python route preflight, task-inspection, qualification-assertion and
case-observer scripts (`cortex_inspect_task`, `cortex_qualification_assert`,
`cortex_qualification_observer`, `cortex_timeline`, `cortex_trace_view`) were removed
without replacement on 2026-11-16. A live run records the owner-selected route,
and an unrun assertion is reported as unrun, never inferred as passed.




## Question and submission regressions

For changes to question continuation, recovery, or report submission, run the
focused runtime checks before package/profile checks:

```
umask 022 && timeout 900 cargo test --locked --offline -p cortex-core -p cortex-engine
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --test native_sessions
```

Documentation changes have no catalog test: the markdown-link check is
`cargo test -p cortex-xtask --test repo markdown_local_links_resolve`, plus
source-backed link/command inspection for affected pages. It does not validate
every documentation command.

The recovery tests verify exact option/custom answers, renewed bounded planning,
exactly-once answer consumption and continued rejection when no proposal arrives.
The submission tests cover required report forms, publication references,
argument validation and retained safe diagnostics. They cannot establish that a
live model serializes correctly or complies with the schema.

The earlier isolated Desktop question run is partial, not an overall pass: a
coordinator form rendered and its answer mapped, but the task then stopped with
`structured_proposal_missing`; batch and worker scenarios were not reached.
A later controller repair fixes a recovery-counter defect, but does not turn
that historical run into a pass. Repeat only under an explicitly requested,
isolated Desktop qualification and record actual rendered outcomes separately.
The actual Desktop owner-selected route was `codex-acp/gpt-6-luna`; do not
substitute another route. Package identity and the full executable scenario
must be handed to the Desktop QA owner after final stamping.

### Fast Workspace web loop

Every functional check of a Workspace change (service, UI, routing behavior and
so on) runs here first, together with the targeted no-paid automated tests, and
before any package is built. A Dev archive, Release `.deb` or APK is built only
after these checks pass. A problem found later in a build or desktop
qualification is reproduced and fixed through this loop and targeted tests, not
by rebuilding packages after each fix.

From the checkout, with the pinned Rust toolchain, Node 22.20 or newer with
`node:sqlite`, installed `packages/workspace-ui/node_modules`, Git and a local
Chrome/Chromium:

```bash
umask 022
# Builds the Dev service incrementally, opens the private loop, and stops on Ctrl-C:
bash scripts/web-dev.sh run
# Or start with synthetic history and run the bounded headless smoke:
timeout --kill-after=5 300 bash scripts/web-dev.sh run --seed -- node scripts/web-dev-check.mjs
# Separate no-paid Chromium latency regression, with four synthetic task histories
WEBDEV_SEED_PROFILE=latency timeout --kill-after=5 300 bash scripts/web-dev.sh run --seed -- node scripts/web-dev-check.mjs
```

The latency profile measures 20 pairs of chat and Task plan openings in rotation,
including the first visit to each task. Each history has 1,200 rows and four
synthetic worker nodes. Startup holds prevent recovery from launching engines.
There is no concurrent engine workload. The evidence directory contains
`latency.json` with the projected worker states and individual measurements.
Timing starts at pointer down and ends at the second consecutive animation frame
with matching visible content. This allows a paint opportunity but cannot
measure hardware presentation. The 19th fastest sample in each series must be
at most 300 ms. Local feedback for one message and one fifth-task draft save
must each appear within 100 ms. The report separates the bridge refusal of
the message from the real service receipt for the draft. It cannot establish
message delivery or the latency of starting a fifth execution.

Each opening also records the click at window capture and at the target,
the first matching DOM text, and the first visible frame. Network times
share the pointer-down origin. A negative start marks a request already in
flight. Headers and decoded replies are observed in the page, so their times
include browser scheduling. A null reply time means the reply had not been
observed by the sample snapshot. The driver polls for completion outside the
measured interval.

The foreground launcher creates a private HOME and XDG roots, a disposable Git
project, and an isolated Dev service. Vite serves a development-only entry with
hot reload on loopback. Open the private URL in the run directory's `url` file;
its fragment is a capability: do not copy it to logs or reports. The launcher
removes the run directory and stops its children when the driver exits or it is
interrupted. The browser smoke saves its authoritative screenshots in the run's exclusive
directory under `.workspace-build/web-dev-evidence/run-<run-id>/` and prints that
directory. A later smoke allocates a new directory, so it cannot overwrite the
previous run's bytes. The bridge restricts operations and refuses
engine execution; it is not the shipped native transport. Supply a nonempty
draft title when saving a task: automatic model-generated titles are refused.
Without `--seed` the project is empty. With it, the launcher registers the
disposable project, stops the service, seeds its private format-12 store, and
restarts the service: three synthetic tasks have 1,200 transcript rows each,
and the first has a synthetic completed worker and one queued guidance record
addressed to that worker. The record is seeded data, not a delivery receipt.
No worker or engine runs.
The smoke reads a history page, opens its conversation and checks a fresh-document
reconnect: it loads the Settings diagnostics deep link, reopens the capability URL,
expects the restored Settings tab on a connected machine and returns to Home through
the visible `Back to workspace` link. It then checks a Vite module
update on the existing page and restores the source; screenshots are
`seeded-history.png` and `connected.png` in the run's evidence directory. The module
update edits a run-owned copy: the Dev server copies the reviewed
`production/web-dev-hmr.ts` into the run directory and serves that copy in
place of the one import of it from `production/web-dev.tsx`, so Vite's normal
watcher updates the mounted page and the tracked checkout is never written (it
may be read-only). The smoke first checks that the copy equals the reviewed
module, then restores the copy's bytes. The
seed uses Node's experimental SQLite API; it validates the private project
binding and format before writing, and never opens an owner store.

The **slice seed profile** (`WEBDEV_SEED_PROFILE=slice`; the default profile
otherwise) makes the same loop a fixed specimen for the native approval slice
screens. After the store is seeded, the launcher starts the service, observes it,
restarts it and finalizes the accepted result so its identity is consistent. The
seed writes the portable default coordinator preset and routing into the
disposable config without probing an engine, and records the specimen in
`slice-specimen.json` in the run directory: the project, the question task
(`webdev-draft-1` with open question `webdev-question`) and the working, review
and accepted-result tasks (`webdev-draft-2`, `webdev-draft-3`, `webdev-draft-0`).
The web capture and the native service capture read this file instead of
guessing task IDs.

`scripts/webview-ref-capture.mjs OUTPUT_DIR` runs under the launcher and captures
the slice screens in headless Chrome at 1x (`WEBDEV_CHROME` selects the binary):

```bash
umask 022
WEBDEV_SEED_PROFILE=slice timeout --kill-after=5 600 bash scripts/web-dev.sh run --seed -- node scripts/webview-ref-capture.mjs "$PWD/.tmp/evidence-web-current"
```

It first checks that the accepted specimen's result, acceptance and integration
digests agree, then writes `{screen}-{width}x{height}-{theme}.png` for the
conversation question and result, Board and Settings Defaults at 960 x 540,
1280 x 800 and 1920 x 1080, and the phone Home and conversation at 390 x 844,
in light and dark (28 images), plus `specimen.json`. The reference copy is
`.design-evidence/webview-ref/`: `index.md` (capture time, source revision,
routes, known limits), `screens.md` (the webview's styling and structure per
screen with source references; rewrite it when the webview source changes) and
`SHA256SUMS`. It is a reference, not an owner approval.

#### Paid live mode

```bash
bash scripts/web-dev.sh run --live --approval-ref <owner-request-reference> [--project /abs/path/to/disposable/git/repo | --luna-only]
```

This mode can start real engines and spend the owner's quota. It refuses to
start without a nonempty `--approval-ref` naming an explicit owner request for
the current work (see the live rules in `AGENTS.md`); the reference is recorded
in the run directory as `live-approval-ref`. It cannot be combined with `--seed`.

When the owner explicitly requests only Codex GPT-6 Luna, `--luna-only` creates
a fresh disposable project and restricts the private Dev copy to
`codex-acp/gpt-6-luna` at high effort in the light tier. Luna must already be
enabled for automatic light work at that effort. This mode skips OpenCode
enablement and the saved profile registry, keeps one existing native Codex
connection with its session limit, preserves the owner's ceilings, quota
and availability rules, and selects Luna for the coordinator, workers and
seven auxiliary jobs. The disposable copy includes Review in Luna's Preferred
work. The launcher checks native login, then reads the private service's
observed catalogue and confirms the effective review preference before opening
the bridge. Mandatory review uses a fresh reviewer session on the same model.
The bridge refuses profile and preset actions and the settings assistant in
this mode. Verify the rendered selection before sending any paid input.

- The Dev checkout service runs with private per-run `XDG_*` roots and the
  owner's real `HOME` and `PATH` (plus `GH_CONFIG_DIR`, the session bus,
  `CODEX_HOME` and `CLAUDE_CONFIG_DIR` when set), as `qualify-dev-deb.sh` does,
  so `codex-acp`, `claude-agent-acp` and `opencode` use the existing native
  logins. No credential is copied or printed. Login status is recorded by exit
  code only (`live-login-status.txt`; OpenCode's login is not probed).
- `scripts/web-dev-live-settings.mjs` copies the release channel's machine
  settings read-only into the private Dev config root: `connections.json`,
  `routing.json`, `routing-profiles.json`, `defaults.json`,
  `model-availability.json` and `auxiliary-models.json`, and nothing else (no
  `secrets/`, `command-credentials/`, MCP server files, locks, backups or
  stores). A secret-like key in any copied file aborts the run. In the copy
  only, `opencode` is added to the routing providers and `opencode/*` leaves the
  deny list. Because that edit changes the routing document, the copied
  profile registry reports it as modified relative to its applied revision.
- The project is the given repository or a fresh one under
  `$HOME/.cache/cortex-scratch/live-projects/`, removed on exit when the launcher
  created it. A given project must be an absolute Git top level outside the checkout and
  without a `.cortex` or `.cortex-dev` marker; it is never deleted.
- The service's one allowed root is the live project itself, so a project outside
  the private run directory registers and activates.
- The bridge (`WEBDEV_LIVE=1`) additionally allows task edit/start, answering
  decision cards (`decisions.answer`), the `executions.prompt`, `executions.control`
  (Pause, Stop, resume) and `executions.cancel` methods (forwarded as direct socket
  methods, not wrapped in `workspace`), worker control, question and permission
  resolution, result review, and the `product.task`, `product.sprint`,
  `product.message`, `product.comment` and `settings.assistant` machine operations;
  the seeded and default modes keep refusing them. Its operation policy is
  `scripts/web-dev-policy.mjs`, tested by `node --test scripts/web-dev-policy.test.mjs`. It stays on loopback behind
  the capability fragment in `<run>/url`.

Choose a light model route yourself; do not escalate. Record rendered outcomes
and report paid checks that were not run.

Native history-follow is not forwarded by this bridge, and worker messaging is forwarded only in paid live mode.
For a no-paid substitute, use the mocked-machine worker-message test in
`packages/workspace-ui/test/real-screens.test.tsx` (the “targets a worker safe
point” case) and the isolated service test
`native_history_follow_is_private_bounded_and_reopens_only_from_its_bound_cursor`
in `crates/workspace-service/tests/service.rs`. The former tests recipient
selection, not real delivery or worker queue isolation; the latter tests the
native follow socket, not its rendering in the web bridge. The seeded completed
worker cannot receive a new message. Its seeded guidance is available in
product facts; the worker view may not show it, so record the rendered result
rather than inferring queue behavior from the projection. For rendered worker-composer exploration, use
the same loopback origin with `/__webdev-worker?view=workers`. This opens the
existing scripted UI fixture, not the seeded project: its worker is simulated,
it has no engine and its transport does not deliver messages. The smoke types
into that composer and saves `mock-worker.png`; it does not prove queue
isolation or delivery. Run these focused substitutes from the checkout:

```bash
(cd packages/workspace-ui && timeout --kill-after=5 180 node node_modules/vitest/vitest.mjs run test/real-screens.test.tsx -t "targets a worker safe point")
(umask 022; timeout --kill-after=5 600 "$HOME/.cargo/bin/cargo" test --locked --offline -j 2 -p workspace-service --test service native_history_follow_is_private_bounded_and_reopens_only_from_its_bound_cursor)
```

For native prompt diagnostics, the no-paid shell-peer regression exercises deadline
and invalid stop-reason failures through managed shutdown and worker retry, plus
success, cancellation and authentication controls. It is not a live engine check:

```bash
(umask 022; timeout --kill-after=5 600 scripts/with-build-storage.sh "$HOME/.cargo/bin/cargo" test --locked --offline -j 2 -p workspace-service --lib prompt_failure_survives_managed_shutdown_and_worker_retry -- --nocapture)
```

For the built-in codebase endpoint, `native_mcp::tests` covers socket path budgets and refusal cases. The contained-server fixture uses the actual bundled binary, while the native handoff fixture uses fake peers; neither alone demonstrates a resumed worker on an installed archive. Installed-package qualification remains separate.

Git writes are not forwarded by the bridge. The smoke separately opens the scripted
`/__webdev-worker?view=git` fixture and confirms project Push with generic, transport
and authentication refusal replies. Its transport performs no Git operation; the
browser check establishes rendered messages, not service classification or a live
Push. Pair it with the isolated machine-entrypoint Push tests in
`crates/workspace-service/tests/machine.rs`; those exercise the service, not browser
rendering. Neither alone nor together is an end-to-end remote Push qualification.

Coordinator Auto cannot be reached through the seeded service: the private run has
no connected engine catalogue, so the production UI offers no coordinator model
control, and the bridge refuses engine execution (which stays refused). The
same scripted fixture therefore also serves `/__webdev-worker?view=coordinator`:
the production Workspace and port over a test-only catalogue (two models, a
Coordinator models list, a classifier choice), an Auto task and its recorded
resolved route, with no engine, account or service. The smoke opens it, opens
the task's coordinator menu by pointer and requires the Coordinator and Routing
strategy sections with Auto, Balanced and Adaptive escalation chosen and the
classifier and model pool shown; it then selects Quality and turns escalation
off, requires each saved setting at the scripted transport, and requires the
resolved route (model, selection reason, confidence) in Run details. The
screenshot is `coordinator-auto.png` in the run's evidence directory. This proves the control and its
rendering, not what the runtime resolves or escalates: routing, classification,
escalation and restart behavior are checked by the targeted source tests
(`native_routes`, `native_runtime` journeys, `native_desktop`) and the exact-archive
desktop qualification stays a separate, later gate. Report the browser step as
passed only when the Coordinator lines above were observed.

The same view also scripts the coordinator dock: `workers=N`, `summary=TEXT`,
`queue=N` and `history=N` set the team size, the lead worker's summary, the
queued owner messages and the coordinator replies (served through the native
history read), and `displayFixture.dock({...})` changes any of them as a live
update would. The smoke types a draft with the caret inside it, then bursts 35
workers, a long summary and 12 queued messages, and requires the field and send
control at the same position, the draft, caret and focus kept, the queue within
its bound, no page scroll range and no native title in the dock.

The bridge also does not support native
file-picker/save-copy operations and many desktop actions. A browser screenshot
is not an installed WebKitGTK, native-shell or real-input qualification.

For exploratory drivers, copy the CDP setup in `scripts/web-dev-check.mjs`:
`call(method, params, sessionId)` sends a command to its private headless
Chrome target and `evaluate(expression)` evaluates in that page. Keep the
capability URL out of output. Examples below belong inside that driver after
the target is attached; select and focus the intended visible control first.

```js
await call("Emulation.setDeviceMetricsOverride",
  {width: 390, height: 844, deviceScaleFactor: 1, mobile: true}, sessionId);
await call("Input.insertText", {text: "a".repeat(100000)}, sessionId);
await call("Input.dispatchKeyEvent", {type:"keyDown", key:"b", code:"KeyB", text:"b"}, sessionId);
await call("Input.dispatchKeyEvent", {type:"keyUp", key:"b", code:"KeyB"}, sessionId);
// Synthetic paste tests the paste handler, not the operating-system clipboard:
await evaluate(`(() => { const d = new DataTransfer(); d.setData("text/plain", "p".repeat(40000));
  document.activeElement.dispatchEvent(new ClipboardEvent("paste", {clipboardData:d, bubbles:true, cancelable:true})); })()`);
await call("Input.dispatchMouseEvent", {type:"mouseWheel", x:200, y:500, deltaX:0, deltaY:-600}, sessionId);
```

For tab navigation, find a visible named tab, get its current bounding rectangle
as the smoke does for a button, and dispatch mouse press and release there;
re-query after navigation rather than reusing coordinates. Use a phone-width
viewport before opening the task and a desktop viewport separately. Record
caret position, visual stability and elapsed input time, not just final value.

Before a workload, use `evaluate` to install
`window.__longTasks = []; new PerformanceObserver(l => window.__longTasks.push(...l.getEntries().map(e => e.duration))).observe({entryTypes:["longtask"]})`.
Read `document.querySelectorAll("*").length`,
`performance.memory?.usedJSHeapSize ?? null` and `window.__longTasks` before
and after navigating. Heap and long-task support vary; unavailable is not zero.
Record browser, viewport, workload, counts and timings. Programmatic paste is
not OS clipboard evidence; use a separately qualified native real-input check
for that boundary. Do not copy credentials or use owner projects or stores.

### Native Workspace dev loop

The native Slint desktop app (`apps/cortex-workspace-slint-desktop`) has its own
no-paid loop, next to the web loop above. The web loop is removed later together
with the old stack; until then the native loop reuses its disposable service.

```bash
umask 022
# Seeded service plus the app on a private authenticated Xvfb (X11 backend):
bash scripts/native-dev.sh --xvfb -- --log-events --measure 15
# The app on the developer's own display; the backend follows the session
# (Wayland when WAYLAND_DISPLAY is set, otherwise X11):
bash scripts/native-dev.sh
# Or explicitly select Wayland:
bash scripts/native-dev.sh --backend wayland
```

`scripts/native-dev.sh [--xvfb] [--backend x11|wayland] [-- APP_ARGS...]` builds
`cortex-workspace-slint-desktop` with `--locked --offline` (Dev channel, shared
build storage), then runs `scripts/web-dev.sh run --seed --native-no-engine`
with the app as its driver. The isolated Dev service uses private HOME and XDG
roots, a disposable Git project and the seeded synthetic history described above.
The native-only opt-in selects a refusing route provider on startup and restart;
browsing works, but new task starts and independent engine-capable helper operations
are refused. This boundary is not a sandbox for arbitrary developer commands.
The native path does not start Vite or require `node_modules`; Node is used for seeding. Everything after `--` goes to
the app, for example `--log-events` (event categories only), `--measure SECONDS` or
`--snapshot PATH`. `--xvfb` starts an Xvfb with a private authority file, checks
that an unauthenticated client is refused and always selects X11 (`--xvfb` with
`--backend wayland` is refused). No headless Wayland compositor is a prerequisite:
without one, a Wayland run uses the developer's live session for a bounded time and
changes no setting. The script never writes the system temporary directories. It
removes its Xvfb and scratch on exit, failure and interruption; the web loop removes
the service and the fixture. It does not touch the release package or
service, production stores or the owner's projects.

The Slint executable is not part of the Dev `.deb` composition (the package copies
`cortex-workspace-desktop` and `workspace-service`), so this loop does not by itself
trigger the desktop archive gate.

A connected event alone does not establish board delivery. With `--log-events`,
look for the connected, project-change and board-change events. On a fresh
seeded run the first board adds three task rows. Check for request, submission
or store update errors before treating the run as successful. To capture the
loaded shell, pass `--snapshot PATH --snapshot-at-ms 4500` and check that the board
event precedes the snapshot. The delay is measured from the first frame; it
does not wait for service replies.

The screen-check harness captures the shell without a service, through the Slint
testing backend and a private authenticated Xvfb that it starts itself (it needs
`Xvfb`, `xauth`, `mcookie` and `xdpyinfo`):

```bash
umask 022
bash scripts/native-screen-check.sh <fresh-task-key>      # writes .design-evidence/<key>/
bash scripts/native-screen-check.sh --verify <task-key>   # re-checks files and hashes, no display
```

For the approval slice, `--verify s05` also checks the recordings and
webview-reference inventories and hashes, the service capture's manifest,
specimen and hashes, and the 28 side-by-side comparison pairs: each side is
checked against its source pixels. It needs no display.

`scripts/native-service-capture.sh` captures the same slice screens from the
real desktop app against the seeded, no-engine service of the slice profile (it
starts `native-dev.sh --xvfb`, so it needs the same tools):

```bash
umask 022
bash scripts/native-service-capture.sh [--output NEW_DIRECTORY] [--question-task ID --result-task ID]
```

The output directory (default `.design-evidence/s05/service`) must not exist and
its parent must; the set is moved into place only after every capture succeeds.
Task IDs default to the specimen file and must be distinct. For each capture the
app (`--service-capture STATE PNG`) prints a `NATIVE_SERVICE_READY <state> <route>`
marker once the screen shows service data, and the script rejects a missing or
different marker. The output is 28 PNGs (`{screen}-{size}-{theme}.png`, the
webview's names), `manifest.json` (route, readiness marker, binary hash, checkout
head and tracked-diff hash), `specimen.json` and `SHA256SUMS`. In this mode the
service serves Settings through a passive configuration read that starts no
catalogue or usage refresh and still refuses `config.action`.

See [native screen acceptance](../cortex-workspace/testing-and-acceptance.md#native-screen-acceptance)
for what each ported screen must provide.

### Standalone Cortex Workspace desktop

In the installed desktop window, **Ctrl+Shift+F12** opens the local WebKit inspector through GTK, including in the Release package. Check that the inspector displays the current document and that closing it returns to the same Workspace window. Plain F12 in the code editor remains Go to definition.


Run all functional checks first in the [fast web loop](#fast-workspace-web-loop)
with targeted tests, before any build. Build an archive only after they pass,
and build it once and reuse it. If qualification finds a problem, reproduce and
fix it through the web loop and targeted tests; do not rebuild after every fix.
As a final step, build and qualify one fresh Dev desktop archive when the change
affects packaging or package composition, the Tauri/native desktop shell, installation,
service startup or service integration, or when the owner asks. UI-only and
service-internal changes do not alone trigger this archive gate. When triggered,
qualify the exact archive, install it on the owner's computer without requiring
a typed sudo password, and leave it installed for inspection. The standing
approval `owner-answer-2026-11-29-dev-deb` covers exactly one short paid
standalone Workspace Dev `desktop` scenario on the owner-selected light-tier
model per qualifying task. It does not cover additional scenarios or
any release-channel installation.

Smoke and drive run the extracted **Dev channel** package as the owner: real
HOME, session bus and keyring, the existing native Codex/Claude logins and the
existing GitHub CLI login. Use private Dev XDG roots, private authenticated Xvfb
and a disposable Git project. There is no nested sandbox lab. Never install,
modify or restart the release package or service, or use or change the owner's projects, settings, registrations or stores during
qualification.

Run from the checkout. Use the host outside-command route for qualification and
an authorized full-host route for installation. Stamp first if the payload
changed. Set `archive` to the absolute path printed by the builder and reuse it
throughout; set `SMOKE_DIR` to the evidence directory printed by the successful
smoke of that archive. The installed-package gate remains required before
placing the archive on the owner's host. An explicitly authorized Dev clean-only check can omit upgrade testing; this does not waive the clean installed checks or replace the smoke, paid desktop scenario or separate host installation.

```bash
bash scripts/qualify-dev-deb.sh probe
(umask 022; bash scripts/build-dev-deb.sh)
bash scripts/qualify-dev-deb.sh smoke --xvfb --archive "$archive"
# After the installed desktop real-input gate passes for this archive:
env -u SUDO_ASKPASS bash scripts/qualify-dev-deb.sh install --archive "$archive"
bash scripts/qualify-dev-deb.sh drive --archive "$archive" --smoke-evidence "$SMOKE_DIR" -- /absolute/path/to/foreground-scenario-driver
```

**Model-led live acceptance.** Live acceptance of the window is operated by the
testing model, not by a script: at each step it views the real isolated client
(an actual screenshot), picks the next bounded action from that state, performs
it with one supported input command and inspects the result, diagnosing
deviations as they happen without skipping required observations. Unattended
shell scripts, scenario runners, timed sleeps and auto-click flows never stand in
for the tester. Helpers for isolation, launch, cleanup, single input commands,
observation and evidence, and checklists, are allowed. `probe`, `smoke`, the
verdict-based Adaptive Auto scenario driver described
below and the installed-package gate are fixed check automation: they supply
exact-archive, store and regression evidence but are not the model-led
observation. **Current limit:** `drive` runs one trusted foreground executable
(40-minute bound) and tears down the private Xvfb, service and desktop when it
exits; it has no hold-open or attach mode, and no other supported mechanism lets
a model operate that drive window step by step. Until one exists, record the
model-led interactive observation as not run with that reason; do not treat the
fixed driver as a substitute or waive the gate. Authorization, the paid-scenario
limit, archive binding, the installed gates and teardown are unchanged.

See the [installed desktop real-input gate](#installed-desktop-real-input-gate)
for the separate disposable installation check. Retain the archive SHA-256,
installation evidence, the smoke and drive evidence directories, and the paid
approval reference with the qualification result.

**Adaptive Auto scenario driver.** `scripts/qualify-dev-auto-driver.mjs` is the
foreground driver for the Auto coordinator scenario (`scenario-ui` registers a
disposable project and creates and starts one Auto task through the rendered
window with XTEST input, then observes the project's private store). It exits 0
only when the verdict in `scripts/qualify-dev-auto-verdict.mjs` passes, and it
writes `route-pins.json`, `verdict.json` and screenshots to `CWQ_EVIDENCE` either
way. The default `--expect=classified` requires exactly one task in the project,
state `COMPLETED`, an Auto coordinator mode, and a final coordinator pin whose
source is `auto` and whose classification origin is `llm` (the light auxiliary
classifier answered): a real confidence above zero, a task type, no `classifier_*`
or fast-path reason code, and a resolved engine, model and effort that match the
pinned launch effort and are recorded as sufficient. A fast-path, cache or
fallback resolution, an escalation as the last pin, a pending, failed, cancelled
or blocked task, zero pins, zero or several tasks and a missed deadline all fail.
The prompt must be longer or more involved than the fast path accepts, so a
classifier call actually occurs. The fallback is kept as a separate outcome:
`verdict.json` reports `fallback:<category>` with the safe category the runtime
records (`classifier_no_route`, `classifier_launch_failed`,
`classifier_engine_error`, `classifier_timeout` or `classifier_invalid`), and
`--expect=fallback` is the negative control that passes only for such a recorded
category on a completed task. The driver reads recorded store rows; it does not
read rendered text, so the resolution shown in the window is evidenced by the
screenshot of the task's Run details, not by an automated text check.
`node --test scripts/qualify-dev-auto-verdict.test.mjs` runs the no-paid cases of
the verdict, including the negative ones.

- `probe` prints host facts and never fails on a gap: tools, display and
  session variables, exit codes of `gh auth status`, `codex login status`,
  `claude auth status`, `sudo -n true` and `docker info`, free space of the
  checkout and `/tmp`, and the newest local Dev archive. The runtime records the
  same kind of facts for every task at start (see the
  [environment section of the capsule](../features/recovery-capsules/index.md#native-retained-state-capsule-current-rust-runtime)),
  so plans start from them instead of discovering them hours later.
- `smoke` and `drive` use the exact archive: both accept a given path or
  `--archive newest`; only `smoke` can build without `--archive`. Reuse an
  archive instead of rebuilding: every build is retained (the newest two per
  channel; see [build hygiene](packaging.md#build-output-hygiene)). The launcher
  checks that the package is `cortex-workspace-dev` and that its SHA-256 matches
  its build manifest. Ordinary smoke runs the Docker-backed
  [no-paid bundled-engine check](packaging.md#offline-workspace-engines) inline
  and records a binding to the archive and gate output. Drive verifies and reuses
  that binding from its complete matching smoke; for older smoke evidence without
  the binding it reruns the gate. A mismatched binding fails closed.
  [Marketplace mode](#mcp-marketplace-qualification-matrix) verifies a separate
  packaging receipt instead. The launcher then extracts the archive with
  `dpkg-deb -x` (no maintainer scripts, no dpkg registration).
  The [extracted Dev startup contract](../configuration.md#workspace-dev-extracted-package)
  gives the run five private XDG roots and its own
  `run/cortex-workspace-dev/service.sock`; the extracted app cannot fall back to
  an installed unit, and `CORTEX_ROUTING` is unset. `GH_CONFIG_DIR` and
  `DBUS_SESSION_BUS_ADDRESS` point at the owner's real gh configuration and
  session bus, so logins and the keyring stay visible without copying anything.
- Required smoke and drive both use private authenticated Xvfb. An ad hoc smoke
  may use the owner's display with `--real-display`, but cannot qualify drive.
  The service, Xvfb and desktop each run in their own process group, which
  teardown stops; the per-run scratch directory is removed and the archive and
  evidence are retained.
- `smoke` reads the saved portable routing profile and selects its first
  enabled native light coordinator at the minimum allowed effort for that tier.
  It applies this coordinator default in the private run and verifies the native
  login, the observed adapter catalog and the effective setting over its own
  socket. It clicks the window with XTEST and keeps a screenshot. It sends no
  prompt and makes no paid call. The GitHub CLI login is recorded as a fact.
  Use `--light-route ENGINE/MODEL:EFFORT` to qualify a specific allowed
  coordinator for the scenario, such as a route whose native account has
  observed capacity. The configured order here is independent of the sprint
  resolver's quota ranking. A reported exhausted quota blocks the run.
  Add `--verify-service-restart` to smoke to exercise replacement of the extracted
  service before those checks. This records the original and replacement process
  identities and the new verifier receipt without starting a task.
- `drive` additionally runs a trusted absolute foreground executable (an absolute
  interpreter and script are fine) for an explicitly authorized paid scenario,
  bounded to 40 minutes. It receives HOME, the private XDG values, DISPLAY,
  XAUTHORITY and `CWQ_PROJECTS` (allowed root), `CWQ_SOCKET`, `CWQ_WINDOW` (X11
  window ID) and `CWQ_EVIDENCE` (write sanitized artifacts here). Drive confirms
  the same portable settings and observed light route as smoke before starting
  the driver, which receives the engine, model and effort in `CWQ_LIGHT_ENGINE`,
  `CWQ_LIGHT_MODEL` and `CWQ_LIGHT_EFFORT`. Register only a
  disposable Git project under `CWQ_PROJECTS`, keep remote access off, pass no
  secrets in argv or evidence and leave no background processes. Before paying,
  the driver reads machine `config.read` on its own socket, checks the owner-selected
  light route and default (also in the rendered app) and checks native login by
  exit code. For a one-call MCP scenario, use the ordinary Start and direct
  answer path. Count all authorizations and replies for the task: a duplicate,
  owner question, pending reply or a nonterminal answer fails the cell. Require
  the [exact-arguments digest](../features/mcp-marketplace/index.md#verification),
  matching call and answer channel, and durable `COMPLETED` state. The direct-answer observer rejects a missing or different answer actor: the persisted `ANSWER_SUBMITTED` payload actor must match the exact settled coordinator channel. Never answer
  a question or launch a second task to make a failing cell pass.
  For restart qualification, add `--restart-service-once` to `drive`. The
  driver must observe the exact live task, execution and durable steering event
  before atomically publishing `request.json` in the private `CWQ_RESTART_DIR`.
  The request contains `taskId`, `executionId` and `steeringEventId`. The
  launcher stops its extracted service and starts the same executable with
  the same private state and configuration. It verifies the replacement owns
  the listening socket using Linux peer credentials (Perl Unix socket support)
  and has produced a fresh nested-verifier receipt, then
  publishes `restarted.json` in the control directory and retains the same
  record as `service-restart.json` in the evidence directory. The driver
  must observe reconnection in the same window and verify the original task
  continues without pressing Resume. The launcher fails on a missing or
  repeated request and cleans up both service process groups.
  `--capture-opener` puts an `xdg-open` recorder first on the desktop's
  PATH: it records one SHA-256 per HTTPS argument in `opener.sha256` (compare them
  with an independent GitHub URL readback) and proves handoff, not navigation; an
  opener that bypasses PATH is not captured. Without it, external openers may open
  in the owner's browser.
- `install` validates and snapshots the exact `cortex-workspace-dev` archive.
  It first tries the machine's root-owned `/usr/local/sbin/cortex-install-local-deb`
  with `sudo -n`. Where that route is unavailable or only supports Release,
  the launcher uses `sudo -n apt-get install -y --no-install-recommends` on the
  verified snapshot. Both routes require existing host authorization. A generic
  `sudo -n true` probe cannot establish permission for either one. A missing
  build path or manifest and a helper path refusal with a failed apt fallback
  produce a technical package admission result. A sudo recheck cannot fix that
  archive input. Routine
  qualification keeps both routes noninteractive even inside a Workspace command
  with `SUDO_ASKPASS`. For a separately requested interactive installation the
  launcher accepts `install --askpass --archive PATH`. On a machine provisioned
  for signed Dev archives, sign the exact gated archive with the existing
  `scripts/cortex-xtask.sh update-sign "$archive"` command before installing
  it. Keep the resulting checksum and signature beside the archive. If host
  access or noninteractive authorization is unavailable, retain the failed or
  unrun installation and its reason; an extraction is not an installation.
  The host installation is for owner inspection; smoke and drive never launch
  the installed service or use its data.
- `bash scripts/qualify-dev-deb.sh cleanup build-XXXXXXXX` removes explicitly named
  local Dev build pairs; `cortex-xtask clean-builds` keeps the newest per channel.
  Neither should be used to uninstall the Dev package.

**Environment problems are facts, not stops.** A missing display, tool or login
does not end the run: the launcher records it as an unobserved step, continues
with what it can observe (for example a service-only run without a display) and
exits 3 with the list. The task then adapts: use a private Xvfb or the owner's
display, install a missing tool (through the owner's password prompt when it needs
`sudo`), ask the owner to log in through the question route while other work
continues, or report the step as not run. Exit 1 is reserved for product or
archive failures (wrong package, hash mismatch, socket or window never appearing,
settings readback failing, the driver failing). An unobserved step is never a
pass: apply the [qualification evidence rules](../../AGENTS.md#qualification-evidence-discipline)
and bind results to the exact archive and session. A screenshot, rendered input,
socket evidence, native auth and scenario completion are separate checks.

The evidence directory under `.workspace-build/dev-evidence.*` holds the ledger
(commands, exit codes and output digests, never output bodies), the host facts,
the archive digest, the readiness readback and the screenshot. A desktop window
does not qualify phone-width behavior. This route is not the
[installed desktop real-input gate](#installed-desktop-real-input-gate), a
physical-device check or release acceptance.

#### MCP Marketplace qualification matrix

For a separately owner-authorized paid desktop run, use the wizard to probe,
grant and install each eligible package, then verify one tool result per cell
through the rendered app and the disposable project's store.

| Package | Install path | Expected tool | Codex | Claude |
| --- | --- | --- | --- | --- |
| Time | PyPI (`uvx`) | `convert_time` | Required | Required |
| Filesystem | npm (`npx`, one read-only directory) | `list_directory` | Required | Required |

Docker/OCI is excluded from Marketplace qualification. The former Terraform
cells for Codex and Claude were not run and are excluded, not passed.

Stamp and build the Dev archive separately. Before starting Marketplace
qualification, run `package-engines` on that exact archive as a separate
packaging step. It uses `docker build` and `docker run` to run the
[bundled-engine check](packaging.md#offline-workspace-engines); it makes no paid
call. Package building can also use Docker. Package cleanup is separate too:
`qualify-dev-deb.sh cleanup` uses `docker ps` when a build has a `container.cid`
file, to refuse deletion while that container exists. Do not run the general
`qualify-dev-deb.sh probe` for this matrix: it calls `docker info`. Check any
remaining non-Docker prerequisites directly.

```bash
archive=/absolute/path/to/cortex-workspace-dev_...deb
# Packaging only (uses Docker):
bash scripts/qualify-dev-deb.sh package-engines --archive "$archive"
# Set this to the Evidence directory printed by the successful packaging step:
bundled_evidence=.workspace-build/dev-evidence.PACKAGED
bash scripts/qualify-dev-deb.sh smoke --mcp-marketplace --archive "$archive" \
  --bundled-evidence "$bundled_evidence"
# Only for a separately authorized paid scenario; use the passing smoke's Evidence directory:
smoke_evidence=.workspace-build/dev-evidence.SMOKERUN
bash scripts/qualify-dev-deb.sh drive --mcp-marketplace --archive "$archive" \
  --bundled-evidence "$bundled_evidence" --smoke-evidence "$smoke_evidence" -- \
  /absolute/path/to/foreground-scenario-driver
```

Marketplace smoke and drive require an existing archive and private
authenticated Xvfb; `--real-display` is not allowed. All three commands accept
`--archive newest`, but an absolute path prevents a newer build from being
selected between steps. Retain the packaging and smoke evidence directories.
Both Marketplace commands refuse missing or mismatched packaging evidence;
they verify the passing receipt against the exact archive SHA-256 and the
retained gate output, then record the receipt digest in their run ledgers.
Drive additionally requires a passing Marketplace smoke bound to the same
archive and packaging receipt. An older smoke without that binding cannot
qualify drive.

Marketplace smoke and drive do not run the Docker-backed bundled-engine
check or the launcher's Docker host check. The extracted Dev service skips
Docker preflight before executable lookup at startup, on task refresh and on
recheck. The launcher requires the service's acknowledgement
`qualification_docker_preflight=not_applicable`, saves it in
`docker-preflight.out` and binds it to the service process and archive in the
ledger. Drive requires that marker from the passing smoke. The marker records
an omitted probe, not a successful Docker check or an audit of all
subprocesses. This mode is not a general Docker sandbox: ordinary host
diagnostics and manual MCP are unchanged.

Keep historical results bound to their original archive, task and session.
A no-paid smoke of a new archive establishes startup observations only; it
does not renew historical tool-call results or pass any cell above.

## Desktop build diagnostics

The desktop, production UI and prototype share bounded vendor/application chunks;
the normal Vite 500 kB threshold stays enabled, with source execution order preserved.
The pre-paint theme script remains a synchronous classic public asset; Vite resolves
its public-root URL to the configured relative production base.

The only npm output exception is the three exact locked React Native 0.81.5 toolchain deprecations (inflight 1.0.6, rimraf 3.0.2, glob 7.2.3): compatible replacements are unavailable in the offline cache.
`cortex-xtask npm-ci` matches complete notices against the lockfile,
prints an exception count, and preserves every other diagnostic and npm exit status;
it does not change dependencies, disable audits beyond the existing build flags,
or filter peer/version notices. Revisit the exception when upgrading the SDK/toolchain.

Dependency scanning stages both actual ELF files under a Debian package root
with its `DEBIAN` directory, rather than analyzing unstaged build outputs.
The only dpkg output exception is Ubuntu libc6's two merged-/usr loader-alias notices: the pinned dpkg emits them unconditionally and has no offline fix.
`cortex-xtask shlibdeps` applies that exact exception only after a
successful scan and only when the loader symlink resolves to the expected
canonical library; unknown notices, failed scans and derived dependencies remain intact.
Binary package metadata includes Section and Priority.

The shared dev/release builder restores package manpages before apt installation
by removing only Ubuntu's `/usr/share/man/*` dpkg exclusion. This supplies the real
xz and g++ alternatives targets instead of suppressing missing-target notices or
creating placeholders; the image build checks both targets are nonempty.

Retain the full build output and inspect it, not only an excerpt:
`grep -niE 'warn|warning' /absolute/path/to/build.log` must return no matches.
A zero-match build log is not an installed-package gate or live-engine qualification.

## Installed desktop real-input gate

Before handing a desktop archive to an owner, run this check against that exact
archive, sequentially, never on the owner's session:

```sh
scripts/cortex-xtask.sh installed-gate --archive /absolute/path/to/candidate.deb --prior-archive /absolute/path/to/previous-owner.deb --evidence .workspace-build/installed-new
# Dev only, when the owner explicitly directs skipping upgrade testing:
scripts/cortex-xtask.sh installed-gate --archive /absolute/path/to/candidate.deb --upgrade skip --evidence .workspace-build/installed-dev-clean
# For a release-channel archive and the exact previous release archive:
scripts/cortex-xtask.sh installed-gate --channel release --archive /absolute/path/to/candidate-release.deb --prior-archive /absolute/path/to/previous-release.deb --evidence .workspace-build/installed-release-new
```

The gate options are `--channel dev|release` (default `dev`), `--display both|x11|wayland` (default `both`), `--close-cycles N` (1-10), `--native-engine FILE` and `--evidence DIR` (required, with `--archive` and either the exact `--prior-archive` or the expressly authorized Dev-only `--upgrade skip`); it runs through Docker only, and `scripts/cortex-xtask.sh check-real-input`, `check-install`, `check-systemd` and `check-bundled-engines` are its individually runnable container-side stages. The gate container has no `python3`, and the gate fails if one is present (after the image and after the install) unless the archive's `Depends` names `python3`; the evidence records `python_required_by_archive_depends`. The shipped archive depends on no Python. The same container build emits `native-fake-engine` beside the archive. The
gate requires that no-paid Rust peer (or an explicit `--native-engine` path),
retains its hash, and adds a native task journey in each clean/upgrade display
scenario: real-input create/Start to runtime-certified completion, then a second
task's Stop/Resume to completion. Native execution, settled processes and
contained checks are observed in that disposable project's store; the result
must also render. Exactly two distinct completed native task identities per
scenario are required. The peer is test-only and never part of the Debian payload.

On Linux the builder launches the gate from its running executable. The gate
stages that executable in its private Docker context and retains the copy until
the final digest check. Replacing Cargo’s output path does not change the
running harness. A different harness or fake engine in the image fails the
build. The builder also checks the harness digest in the returned result.
The harness checks the project-side anchor and its matching store database in
the disposable user's channel state root before using store rows as evidence.
It reads format-14 rows through Core's read-only open of the database and its
history file, and reads archived format-12 rows from SQLite. Removal and upgrade
checks compare the anchor and database hashes. For format 14 they also compare
the `history.index` hash.

The installed gate and the standalone bundled-engine check build without a shared
image tag. Each invocation loads its image into the local Docker store and
checks the full image ID from its private build output. Containers start by that
ID with pulling disabled. Rechecking the same archive does not rewrite a tag;
the installed gate records the ID it used in `result.json`. The checks clean
up only their own containers and scratch files; they do not remove images or
prune Docker caches. The archive SHA-256 binds the input, not ownership of a
Docker image or tag. The sequential qualification procedure above still applies.

The installed gate also checks the bundled `codebase-memory-mcp` daemon in a
checkout whose original runtime path fits the former directory limit but exceeds
the pinned daemon's socket budget. The packaged service uses the same no-paid
peer to exercise the OpenCode ACP handoff and the Codex launcher handoff. In
each route, the peer discovers `list_projects` and calls it, then the harness
pauses the worker, restarts the installed service and resumes the same task.
The replacement worker must discover and call the tool again. Each result is
bound to its own worker channel and assignment. The catalogue must contain
exactly one `main` project whose `root_path` is the fixture checkout; the
matching `NATIVE_CODE_INDEX` event binds the returned project name to that
channel, so a foreign or unindexed entry cannot satisfy the gate. Evidence
includes the installed service and daemon hashes and observed distinct service processes. The
`--only-phase bundled-mcp` option runs this protocol scenario for diagnostics.
The full gate is required for archive acceptance.

Before each native journey starts a task, the input driver explicitly selects its
fixture project in the creation form and checks that form's selected project.
It then reads the saved, unstarted draft from that project's validated store and
binds subsequent state checks to that draft's execution. A visible New task
control during project activation does not prove that navigation has completed.
The two completed journey receipts must name distinct drafts in that one project.

The build-integrated equivalent is
`scripts/cortex-xtask.sh build-deb --check-installed --prior-archive /absolute/path/to/previous-owner.deb` (the `scripts/build-dev-deb.sh` and `scripts/build-prod-deb.sh` wrappers pass the same options).
It forwards the selected build channel, including official `--release` and local
`--local-release`; the latter remains non-official and does not gain publication
eligibility by passing the gate. Docker must be available without host sudo. The command creates privileged
disposable PID-1 systemd containers, with a lingering desktop user and private
buses, HOME, Xvfb/Openbox and a real headless Mutter compositor. No host home,
display, bus, cgroup filesystem or daemon socket is mounted. Container privilege
is not hostile-code isolation. Image preparation downloads runtime libraries;
the installed runs have no network and no real engine accounts.

Each display is checked after plain apt clean install and, unless explicitly skipped for Dev, plain apt upgrade from the supplied prior archive (no forced downgrade or same-version reinstall).
Three project identities, including an unreadable-store fixture, are seeded under
the prior archive before its user-manager restart; upgrade must preserve their registry bytes and display
all three without re-registration. Clean install seeds the same visibility fixture.

A separate synthetic orchestration fixture is seeded **before** the prior install
(or before the candidate clean install): `routing.json`, `defaults.json` and
`routing-profiles.json`. It has six saved profiles, `default` active, Russian message
language and a synthetic exact coordinator route with `thought_level: medium`.
There are no real credentials, native accounts or model calls. Byte equality and
parsed JSON equality are required after the prior install, before upgrade, after
the candidate install/upgrade, after the first GUI launch, and after launching with
the unreadable-project fixture (prior-only stages do not apply to clean installs).
Per-file byte and canonical-JSON SHA-256 values and stage identities are retained;
missing, duplicate, wrong-channel or changed evidence fails acceptance.
Through real pointer input, Settings must show all six profiles with `default`
active and the saved coordinator model and effort, both on first launch and with
the unreadable project present. `default` is active when the machine's profile
picker reads `Profile: default`, every profile row has its own actions button, and
exactly the five other rows offer `Activate…`. WebKitGTK exposes the plain `Active`
row label only as text of a non-showing ancestor, never as its own accessible
object, so the gate does not look for it. These are rendered accessibility checks,
not merely successful config RPCs or preserved files. After these checks only the
synthetic files are removed to restore the empty test account for unrelated
fake-engine journeys; that deliberate fixture transition is retained in output.

Before the interaction journey, the installed desktop starts from a fresh GUI
profile with its service stopped, then starts again with a container-only
`ExecStartPre=/usr/bin/sleep 10` override. The latter must observe systemd's
`start-pre` state. Sampled accessibility must show neither a connection alert nor
Retry before automatic readiness; this is not proof against sub-sample paint flicker.
A separate populated-store launch uses 68 saved tasks, a 31-member sprint and
100,000 retained history rows. Fresh and cached-profile launches must show sprint
task cards without loading/unavailable banners; the cached launch must show saved
tasks while a ten-second service-start delay is demonstrably active. The observed
visible task-link count is retained separately from the fixture\'s 31-member
membership; fixture size alone is not evidence of rendered task cards. Both
startup cases reject the four loading/missing-detail/queue messages as well as
connection alerts.
Sidebar assertions use its named Workspace navigation landmark, not Home's separate
Inbox link, and require it visible before hiding and restored after the next click.
The installed `.desktop` entry launches the actual packaged application.
Accessibility supplies text and geometry only: clicks use XTEST or Mutter's
observed RemoteDesktop pointer API, not DOM events, preload probes or accessible
actions. The saved-plan-with-unloaded-tasks regression must leave Inbox, Archive,
Settings and the sidebar usable. A separate fake-engine journey checks project
registration/activation, description-only creation, real keyboard typing and OS
clipboard text paste, an external GTK file drag through hit-testing (first
observed: the composer's Attach files is enabled, so a composer that refuses
files fails as `composer accepts attachments`, never as a missed drop), start, the
visible coordinator question, opening a synthetic worker, Stop/Resume (Start,
Stop and Resume are the action button of the group named Task composer; each
press must show the exact opposite button there, the only button of that name in
the window, so matching text or a stale control elsewhere never counts),
result/review, every current Settings navigation page and sidebar toggles.
Choosing an answer only selects it; the journey submits the answer form with its
one Send answer control and requires that control to leave (the form hides it
from the press) and the answer to be recorded in the store, not question text
also present in the transcript. Its fixture asks
one question; the one-form batch with its single Send answers control is covered
by the Workspace UI tests, not by this gate.
The Activate control and a directly inserted worker's Work details target must
retain exact text and rectangles throughout stationary-pointer sampling, including
a question-answer reconciliation. Samples retain baseline/current rectangles and
monotonic timestamps; a missing target or any movement fails immediately. The
worker must reach the window before navigation: the task bar's Work details link
must count every worker the store records for the task (one per runtime node
with a delegation provisioning record, as the service lists them), so the
bare label that stands before any worker arrives never satisfies it. Opening a task must expose its
Task progress and details panel, not merely a Start button on the board. Before replacing a fixture after a deliberate stop,
the harness requires an inactive unit with `Result=success`, then clears only that
disposable unit\'s start counter. This separates fixture restarts from the shipped
five-starts-per-minute protection; a failed stop is never cleared or accepted.
The window must close through its own close button, its process must exit and
the installed user service must remain active and answer a read-only status
request. Installed regular-file SHA-256 values and symlink targets are compared
directly with the submitted archive, without relying on optional Debian
\`md5sums\` metadata. The image explicitly includes this package’s documentation;
Ubuntu container images otherwise omit its bundled font licence by default.
Test-only engine files and a user
unit override are confined to the container; shipped payload files are not patched.

Keep the new evidence directory: complete per-scenario output, fixture-only
application/compositor logs, failure accessibility tree and an archive-SHA-bound
`result.json`. Full handoff evidence requires a complete four-scenario `accepted: true`. For an explicitly authorized Dev clean-only check, require both clean scenarios and `clean_only_accepted: true`; upgrade remains unverified. Do not combine
successful pieces of different runs, retry away an unexplained failure, or treat
the presence of this harness as package qualification.
The Linux task window leaves WebKit compositing available; it no longer forces
`WEBKIT_DISABLE_COMPOSITING_MODE`. After the unsaved-file guard and outstanding
write acknowledgements, the native close route calls WebKit’s public
[`terminate_web_process`](https://webkitgtk.org/reference/webkit2gtk/stable/method.WebView.terminate_web_process.html)
for this view and waits for `TerminatedByApi` before destroying the window. This
bypasses the child’s EGL/Skia exit-handler race
([WebKit 305909](https://bugs.webkit.org/show_bug.cgi?id=305909)), not native error detection.
It does not qualify unexpected process recycling or browser-storage durability.
Raw frontend window destruction is unavailable; failed closure keeps the UI open
with a reason. Add `--close-cycles 3` (1–10 supported) to the installed command
for repeated close/reopen checks in every clean/upgrade phase; evidence records
the cycle count. Any allocator/crash output still blocks acceptance.

Inside a disposable GTK display/container, never the owner’s session, run
`cargo test --locked --release -p cortex-workspace-desktop --lib native_renderer_keeps_compositing_available -- --ignored --test-threads=1`
and `cargo run --locked --release -p cortex-workspace-desktop --example rendering_close`.
The view-lifetime regression runs on the process main thread, not libtest’s worker
thread. Default acceleration policy is eligibility, not proof of hardware rendering.
Xvfb/headless software-display runs cannot qualify real-GPU scroll speed or
physical input-to-present latency.

Any failed deadline, error alert, missing response, unstable sampled control or
native allocator/crash diagnostic blocks acceptance, even if the interaction driver
returns zero. A vanished window alone does not prove a clean native process exit. Cleanup removes each owned container even after failure.
No screenshots are taken. Accessibility stability sampling does not establish
absence of paint-only flicker, aesthetic quality, physical GPU/input behavior or
unexercised controls. The worker is a test-only store fixture, not live delegation;
Settings coverage is navigation/rendering, not every possible configuration edit.
The upgrade checks plain apt replacement of a running service, not preservation
of an in-flight model workload. Fake engines do not qualify native accounts or
paid calls.
The gate supports Docker and both Debian channels. `--channel dev` is the default
and requires both archives to be `cortex-workspace-dev`; `--channel release` requires
both to be `cortex-workspace`. Mixing channels fails before container launch.
The release selection uses the `cortex-workspace` service/socket namespace,
`~/.config/cortex` configuration and `~/.local/state/cortex` engine/catalog state.
The project registry remains under `~/.local/state/cortex-workspace`. Dev uses its
`-dev` service/socket, `~/.config/cortex-workspace-dev/cortex` configuration and
`~/.local/state/cortex-workspace-dev/state/cortex` engine/catalog state. The two
channels keep their live databases under their respective [project state roots](storage.md#where-the-database-lives-and-how-it-moves).
All paths are relative to the disposable container user, never the owner.
Supporting a channel is not evidence that an archive passed: the exact candidate
and prior hashes, channel and complete four-scenario result must still be retained.
Existing preload/DOM-driven audits remain supplemental, never a substitute for this
installed real-input gate.


## Cortex Workspace local slice checks (no-paid, plus container)

Focused task-start, busy-state, API, scheduler and service-integration regressions use fake dispatch, fake engines and disposable stores only: distinct tasks in one project start independently, an already-started task stays busy, and crashed starts stay unknown without replay or blocking other tasks. They are Rust tests in `workspace-service` (for example `tests/service.rs`, `tests/native_desktop.rs`, `tests/native_sessions.rs`, `tests/task_actions.rs`) and `workspace-protocol`, plus the Vitest suites of `packages/workspace-domain` and `packages/workspace-ui` and `tests/workspace-busy.test.ts`. They are source/protocol checks, not rendered desktop qualification. Install the checkout-local test dependencies first (`npm --prefix packages/workspace-ui ci` plus `npm --prefix packages/workspace-domain ci`). The service integration tests launch the debug `workspace-service` binary, so build it first:

```
umask 022
timeout 900 cargo build --locked --offline -p workspace-service
timeout 1500 cargo test --locked --offline -p workspace-service
```

The Cortex Workspace local slice is documented in [Cortex Workspace](../cortex-workspace/index.md). Its checks are no-paid: they use fake engines and the scripted protocol peer, and they do not use a production Cortex store. Run them sequentially in the same checkout, after `scripts/cortex-xtask.sh package stamp` when a package payload changed.

```
scripts/cortex-xtask.sh check-pins
scripts/cortex-xtask.sh generate-contract check
node packages/workspace-contract/test.mjs
cargo test --locked
npm --prefix packages/workspace-domain run typecheck
npm --prefix packages/workspace-domain run test
npm --prefix packages/workspace-ui run typecheck
npm --prefix packages/workspace-ui run test
npm --prefix packages/workspace-ui run build
npm --prefix apps/cortex-workspace-desktop run typecheck
npm --prefix apps/cortex-workspace-desktop run test
npm --prefix prototypes/cortex-workspace/desktop run test
scripts/cortex-xtask.sh package check
scripts/cortex-xtask.sh profiles check
```

### Native delta notification checks

Run these focused no-paid checks in the checkout, sequentially. They cover
post-commit notifications and quiet failures, per-project burst, isolation and
stop behavior, and the independent writer's timer fallback including normal
delivery without `native_resync` and recovery from a real gap.

```sh
umask 022
timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline -p cortex-core --features test-observations --test commit_signal
timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline -p workspace-service --features test-observations --lib core_host::
timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline -p workspace-service --test service native_poller_external_fallback_and_reactivation_keep_the_right_generation
```

For the [service broadcast diagnostic](../cortex-workspace/performance.md#native-delta-broadcast-diagnostic),
repeat the following once per medium. Set `scratch` to a private, empty,
disposable directory physically on that medium. Check the backing device with
`lsblk`; the probe checks that its SQLite database and WAL use the expected
device. The fake-engine fixture requires a kernel with Landlock enabled;
missing isolation fails the probe. Use no installed service,
production project or paid engine.

```sh
umask 022
: "${scratch:?Set scratch to the disposable directory on the measured device}"
device="$(findmnt -T "$scratch" -nro MAJ:MIN)" && test -n "$device" &&
  TMPDIR="$scratch" CORTEX_BASELINE_DEVICE="$device" \
  timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline \
    -p workspace-service --features test-observations --test native_desktop -- native-baseline-probe
```

Keep the complete exit status and output, binary SHA-256, process identity and
device mapping for each run. Compare like percentiles and sample populations:
`commit_return_to_task_dto_broadcast` is per emitted task change;
`commit_return_to_covering_broadcast` is per source outbox row. Neither measures
the separate-process fallback or the time until a window paints.

Run the display batch diagnostic on a disposable filesystem. It reports the
submit-to-body and submit-to-commit distributions, initial fragment latency,
WAL growth and transaction count for the available and held writer cases.

```sh
umask 022
timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline -p cortex-core --lib deferred_tests
timeout --kill-after=5s 900s "$HOME/.cargo/bin/cargo" test --locked --offline -p cortex-core --features test-observations --test deferred_latency -- --ignored --nocapture
```

### Android launch diagnostics

Select the phone or emulator by its ADB serial. Run the launch check for the
installed application with only the tags relevant to the check.

```sh
adb devices -l
scripts/check-android-launch.sh SERIAL dev.cortex.workspace/.MainActivity ActivityTaskManager:I AndroidRuntime:E
```

The check records epoch time from the selected device before starting the
activity, then reads matching log messages from that timestamp. To verify
log preservation, write a unique diagnostic marker on the selected device before
running the check and include the marker's tag in the invocation. The launch
window should contain the new activity log, and a separate read of the same
buffer should still find the earlier marker.

### Additional Workspace checks

Remote access and the Android app add these no-paid targeted checks (loopback only: no relay, no device, no emulator):

```
umask 022 && timeout 900 cargo test --locked --offline -p workspace-remote -p workspace-client -p cortex-workspace-android
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --test remote
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --lib remote_policy
npm --prefix apps/cortex-workspace-android run typecheck
npm --prefix apps/cortex-workspace-android run test
```

They cover pairing, the tunnel, refusals, revoke, restart, private-file permissions and the link format; the closed remote method policy and one end-to-end run through a real service on a temporary socket; both request-policy profiles; the phone and Remote access interface tests (`npm --prefix packages/workspace-ui run test`) and the app's shell test. `workspace-remote` and `workspace-client` also cross-compile for `aarch64-linux-android`, and a debug APK of the app was built on the development machine. Not verified: anything on a physical Android device or emulator (install, launch, camera and QR scan, touch, keyboard, Back, lifecycle, network changes), a connection through a relay, pairing between a real phone and a real desktop, the rendered layout gates for the phone markup, the Android job of the release workflow (never run) and the Remote access page in the native desktop window. These are not release gates.

`scripts/cortex-xtask.sh test-fast` (see [test matrix](test-matrix.md)) runs the bounded no-paid cargo and Vitest suites sequentially in one command.

- `cargo test --locked` covers the default member, the headless protocol crate. Focused service checks use `cargo test --locked -p workspace-service`; headless native bridge checks use `cargo test --locked -p cortex-workspace-desktop --no-default-features`. Full native-feature tests require the Docker builder, not host development packages.
- `scripts/cortex-xtask.sh build-deb --test-workspace` (or the `scripts/build-dev-deb.sh` wrapper with the same option) builds the `.deb` for the dev channel in the Docker builder image and runs the locked Cargo workspace tests there. It requires Docker usable without sudo and creates artifacts under `.workspace-build/`. `--release` requires a GitHub Actions manual workflow on clean `main`; `--ci-dev` requires the same on clean `dev`. Local builds default to dev. Explicit owner-run `./scripts/build-prod-deb.sh --check-install` selects `--local-release`, accepts `local-owner-test` at the Rust and packaging guards, and produces a non-official production-channel archive under `.workspace-build/local-prod/build-*/`. Its version ends in `.local` and cannot pass the GitHub publisher's version check. The install smoke is not release-channel installed desktop acceptance; that handoff remains unqualified.
- `scripts/cortex-xtask.sh build-deb --check-install` also runs `scripts/cortex-xtask.sh check-install --artifacts <build>/artifacts` in a clean Ubuntu 26.04 container without build tools or a checkout. It installs runtime dependencies through apt, runs the bundled unit ExecStart as a normal user, checks activation and data-preserving removal, and rehearses upgrading the former archive shape. The removal and upgrade checks compare the project anchor and store database, plus the `history.index` file for format 14. It attempts a user manager and app-driven start; an unavailable manager and denied namespaces are explicitly unverified, never a pass. Synthetic adapter discovery stubs installation/model refresh and is not live engine qualification.
- The native fake-engine journey and visual audit run in a disposable no-network Docker container through `scripts/cortex-xtask.sh check-rendered --artifacts <build>/artifacts`, after a Docker build. `<build>/artifacts` is the build's artifact directory: it holds `cortex-workspace-dev`, `cortex-workspace-service-dev` and `native-fake-engine` (the build container emits the last beside the archive) and optionally `voice-model/` and `voice-fixture.wav`. The default `--display x11` runs the whole journey on a private Xvfb with Openbox and then a separate native Wayland frame and control stage; `--display wayland` runs the whole journey on headless GNOME Mutter instead (the `--journey-wayland yes` spelling is also accepted). `--only common|typography|conversation-workers|review-history|lifecycle|controls|wayland|terminal|voice|attachments` runs one stage, which is for iteration and is never a complete series run; `--build-image no` reuses the image and `--image` names another tag. The harness is the `cortex-xtask` binary itself, copied into the container, so the container needs no interpreter; it runs `--cap-drop=ALL` with seccomp and AppArmor unconfined and `--security-opt=systempaths=unconfined` (the worker sandbox mounts `--proc /proc`), mounts the artifacts and the checkout read-only, and has no network.
- Inside, the harness makes a disposable account (home, config, state and runtime directories under a scratch tree, a private session bus), writes the same engine connection, defaults, routing and catalog files the installed gate writes so the no-paid peer is the only engine, starts the native service with the two-argument form (`<service> <home> <checkout>`) and launches the unmodified desktop binary with a preload compiled in the image, which adds a request file to its web view: the harness reads computed styles and rectangles from the real page while the local WebKit inspector stays closed. Keyboard and pointer input is XTEST through xdotool on X11 and Mutter's remote-desktop session on Wayland, and controls are found in the accessibility tree of the exact process group the harness spawned. The stages are: the common screens with no project in dark and light, window controls and edges (X11 pointer; Wayland through its own stage), project registration through the add-project dialog and its inertness (only `.cortex-dev/owner.json`), activation, task form and draft, a second project, task start, the coordinator question and a multi-line answer, reopening during the question, the result, requesting changes and the second result, a held worker (streaming survives a window close, queue, edit and steer), worker, command and guidance controls, the project views, a Git refusal that stays readable in its form, the offline and disconnected screens, a terminal on a real PTY (resize, theme, retained across a window close, reaped), attachments and the voice round trip. Every screen is audited against the Concept E font order for interface, prose and code. Latin and Cyrillic WebKit metrics check the named system faces before fallback. The probe records which specimens resolve to a named system face and which use a bundled face. A separate forced-font probe loads each bundled fallback from the build and measures its supported scripts. Missing or indistinguishable font evidence cannot establish that a specific system face rendered. It checks each screen against the theme surface and the title-band geometry, for unstyled native controls, box and text shadows, drop-shadow filters, dashes standing for data, clipped control text and plain icons. Any regression exits 1.
- The focused `conversation-workers` stage uses the native service and fixture peer to record an edit and two worker deliveries. It physically opens the worker rows in retained delivery order and checks that each link, route and visible panel agree on the assignment. A primary click on the recorded file reveals the exact inline diff. A secondary click opens the file menu and its Code action opens that file.
- The focused `review-history` stage runs the lifecycle through the second result on the private native service. It uses real input to request changes from the main composer and to open and collapse v1. The check compares the reopened historical text with the original v1 and the new v2.
- The attachment stage runs on its own `attachments` project and window and drives the New task composer with real OS transfer on either display. File drop: a separate GTK window (`cortex-xtask installed-drag-source`, the installed gate's drag source) offers a fixture file as `text/uri-list`, and the real pointer drags it onto the composer; on Wayland Mutter's own Super+Right and Super+Left tiling places the app and the source side by side, because Wayland has no client positioning. The drop target is calibrated by where the page reports the real pointer landed. Clipboard: an independent owner (`wl-copy --type image/png` on Wayland, `xclip -target image/png` on X11) holds a generated PNG, which is read back byte for byte before the real Ctrl+V; the composer must show an image chip. File picker: a real pointer press on Attach files must open the system file chooser in the owned app's accessibility tree, driven with the real keyboard (Ctrl+L, the path, Return); an enabled Attach files that opens no chooser is a failure. Each surface must leave the typed description unchanged. The draft is then saved, the task page must read every file back as an openable chip, and Start must deliver them: the no-paid peer records each prompt it receives while the project holds `record-prompts`, and the coordinator's prompt must carry the exact PNG as an `image/png` block and each text file's body. The project store must retain each file in `source_blocks` by name, SHA-256 and size, and no runtime event may carry the image's bytes. The peer's recorder writes into the project folder and treats a failed write as fatal, while the reviewer works there read-only, so the harness removes `record-prompts` once the coordinator's prompt is in hand; the task must then reach `COMPLETED`. A page that offers attachments where any of this fails is a failure.
- A host capability that is absent is `not_applicable` with the page's own words, never a pass: task worktrees ("A separate worktree per task is not available yet. Tasks work in the project folder."), attachments when the host reports them unavailable ("Attachments are not available on this machine."), and the voice round trip when the artifacts carry no `voice-model/` or `voice-fixture.wav`. Each run records how the desktop process, its WebKit web process and the compositor ended: exit code or signal, stderr reduced to marker counts, and any core by name and size. A real death of any of them is a hard failure. Each requested window close logs exactly one `terminated_by_api` (the product ends the web process on close): the harness counts its requested closes, accepts exactly that many `terminated_by_api` records and nothing else, and reports a missing, extra or differently-caused termination as `web_process_terminated`. The only tolerated accessibility condition is a node the page replaced while every process is alive and the page answers; the action is repeated and logged as `accessibility_node_stale`.
- `scripts/cortex-xtask.sh journey-series --artifacts <build>/artifacts --logs <directory> --runs 5` runs the Wayland journey one run at a time and prints each result on one line; `--display x11` runs the X11 journey. A series run is complete only with exit 0, a valid binary SHA-256, at least one passing screen audit, and exactly one consistent native-evidence/visual-summary/cleanup sequence. Failed or unfinished steps, missing observations, duplicate terminal records, contradictory native evidence and truncated JSON records block completion; `evidence_errors` explains rejected evidence and `not_applicable` lists the steps the host could not offer. Add `--expect-sha256 <digest>` to bind the run to an expected desktop binary. Outcomes are text only; the default and series runs do not capture pixels. It does not replace the owner's review of an installed window. Its workers come from the no-paid native peer's own scenarios (`hold`, `guidance`, `stop-siblings`, `command-restart-1`, `reconcile-question`) through the real service, so it exercises the screens and the owner's controls over real worker processes, not a real engine's delegation.
- `npm --prefix prototypes/cortex-workspace/desktop test` also presses every enabled control of the richest fixture, with exactly the capabilities a real machine offers, and fails on one that changes nothing, sends nothing and goes nowhere. It leaves out menu items, what is already chosen, drag grips and copy buttons, which a test document cannot observe.
- Big-task conversation reads: `CORTEX_BENCH_COPY=<copy of a store> [CORTEX_BENCH_COMPACT=1] [CORTEX_BENCH_TASK=<task id>] cargo test --release --locked --offline -p cortex-core --lib copied_store_tail_walk -- --ignored --nocapture` walks each task's conversation with `history.tail` (or `history.tailCompact`) on an authorized copy and prints pages, rows, bytes, first and slowest page and the whole walk; the compact reads and `history.step` are checked by `cargo test -p cortex-core --lib a_compact_page_leaves_tool_output_out` and `compact_edit_steps_carry`, in the UI by `test/lazy-step.test.tsx` and `test/history-slices.test.tsx` (row slicing), and in WebKitGTK by `node packages/workspace-ui/test/big-feed.mjs <label>` (run it twice: the host is shared). See [performance](../cortex-workspace/performance.md#compact-tool-rows-and-the-services-page-time-2026-12-10).
- Rendered visual QA tools (no Python): the container image `cortex-workspace-rendered:ubuntu26.04` is built by `cortex-xtask rendered-image` (builder stage compiles the C window host and the request-file probe; the final stage is the plain Ubuntu base with WebKitGTK runtime libraries, Xvfb, Openbox, Mutter, xdotool, the AT-SPI registry, git, PulseAudio, xclip, wl-clipboard, sqlite3, a session bus and the builder's Node binary; no interpreter). Drivers: `layout-fit`, `feed-scroll`, `feed-visual`, `pages-shots`, `conversation-shots`, `tabs-visual`, `sprint-graph-render`, `scroll-perf`, `webkit-cpu` and `webkit-performance` run through their `<name>.mjs` launcher and `<name>.driver.mjs`; `flow.measure.mjs`, `focus.measure.mjs` and `sweep.measure.mjs` (prototype bundle, `--network none`) and `timeline-clarity.render.mjs` are self-contained. `cortex-xtask rendered-scrollbar <label>` (inside the rendered image, with the built artifacts) grabs the scrollbar and window edge of the real desktop window with real pointer input; `cortex-xtask check-rendered --artifacts <build>/artifacts` runs the complete owner journey and visual audit against the built binary and `cortex-xtask journey-series` repeats it with the series-evidence rules above. Set `CW_RENDERED_IMAGE` to run a launcher in another image tag.- Big task feed: `node packages/workspace-ui/test/big-feed.mjs <label>` (same container and image as the launchers above) opens a 2,217-row task with 165 workers in WebKitGTK and fails on a main-thread stall over 50 ms, a key over 100 ms to paint, or a shortfall worse than its recorded ratchet, across open, wheel, climb, live updates, typing, screen switching and the worker page. See [performance](../cortex-workspace/performance.md#big-task-feed-recorded-2026-12-10). It runs with the other rendered checks; run it twice on a shared host before trusting one result.
- Rendered layout geometry: `node packages/workspace-ui/test/layout-fit.mjs <label>` (from the checkout, with the `packages/workspace-ui` dependencies installed, Docker usable without sudo, and the `cortex-workspace-rendered:ubuntu26.04` image built) builds the workspace bundle with Vite, serves it with fake data, and runs `packages/workspace-ui/test/layout-fit.driver.mjs` (Node, over the C WebKitGTK window `packages/workspace-ui/test/rendered/webkit-host.c`) in that container (`--network host`) under a private Xvfb with WebKitGTK. Sizes come from the app: 1280×800 and 1920×1080 for the owner's screens, 960×540, 1024×768, 1280×800 and 1872×1100 for the screens held to the full rules, and the window minimum read from `min_inner_size` in `apps/cortex-workspace-desktop/src-tauri/src/desktop.rs` (960×540), with the sidebar dragged to `SIDEBAR_MAX` in `packages/workspace-ui/src/prefs.ts`. A run exits nonzero when a listed screen overflows a bar, wraps a row or label, clips or squeezes text, narrows a pane below its minimum, scrolls sideways, or moves a control when it becomes enabled or disabled while its reason slot does not change. It also fails if an injected fault goes unnoticed. Evidence goes to the git-ignored `.design-evidence/layout-rebuild/<label>`. The gate proves rendered geometry in WebKitGTK on fake data at those widths. It does not prove pointer or keyboard input (see the installed real-input gate), Wayland, colour or visual quality, or any screen outside its list.
- The prototype suite (`npm --prefix prototypes/cortex-workspace/desktop run test`) does not pass. On 2026-11-10 a clean export of commit `8bb66c54` and the working tree both reported 67 failed and 475 passed of 542 tests, with 7 of 19 files failing. On 2026-11-16 the working tree (last commit `2d9c1d87`; a clean export was not re-measured) reported 124 failed and 422 passed of 546 tests, with 7 of 20 files failing: `capability-sweep` (35), `session` (32), `composer-fit` (14), `ui` (13), `phase4` (13), `review` (11) and `orchestration` (6). The added failures include the mockup token identity test, because the shared `packages/workspace-ui` tokens now lead with the bundled Noto Sans and Cousine faces while the prototype mockups do not. Two layout-era expectations in `review.test.tsx` were updated to the approved review layout, and the mockup identity tests assert token identity only. The command exits 1 until these failures are resolved, so it is not a passing check.
- With explicit authorization for a privileged disposable container only, `scripts/cortex-xtask.sh check-systemd --artifacts <build>/artifacts --prior-archive <earlier-dev.deb>` exercises real PID-1 systemd, a lingering disposable user, default-target login startup, desktop-driven service start, active-unit restart on reinstall with a desktop-style start request repeated throughout the replacement (the upgrade hold must refuse it and exactly one invocation must begin, after unpack), the aborted-upgrade hold release through the installed maintainer scripts, removal stop and upgrade from the exact prior archive. With `--prior-archive`, a project registered and activated under the prior archive must report ready again after the plain apt upgrade, after a unit restart and after a user-manager restart (login), with only status reads and no new activation request; a refusal reason fails the check. It mounts no host home, bus, credentials, cgroups or Docker socket. It is opt-in, never part of the ordinary no-paid `test-fast` run, and is not hostile-code isolation. The 2026-11-06 rerun passed against the fresh ordered-version dev archive and the earlier `1.0.6+sha256.f3eee9da173725e1` archive. The harness uses ordinary `apt install` for replacement and fails if it reports a downgrade or does not report one upgrade; only the separate same-version reinstall uses `--reinstall`.
- `scripts/cortex-xtask.sh check-bundled-engines --archive <package.deb>` preinstalls only system runtime dependencies in its image, then installs the archive with `--network none`. It checks real bundled adapters/Node, honest absent versus synthetic login markers, ACP initialize, native versions and unchanged root-owned bundle hashes; it sends no model prompt and does not authenticate a real account.
- Historical (before Landlock replaced bubblewrap for commands): namespace qualification had to name its execution context. On 2026-11-06 the nested worker probe failed under enforcing `bwrap//&unpriv_bwrap`, while an authorized host-direct probe passed with Ubuntu's restriction switch still enabled. The host-direct focused run of the then-current Python discovery and sandbox tests (since removed) passed all ten tests with real namespaces; the Rust namespace checks are in "Native command namespace checks" above. No policy change or package AppArmor exception was made.
- The earlier 2026-11-06 full journey failed at `field_focus_failed:Message backend-dev` with a Request changes dialog still open. After repair, a fresh dev Docker build with workspace tests and install smoke passed; its complete X11 and native Wayland common journeys passed with 118/114 screen audits and zero failures. Both reached Result v2, closed the review dialog, exercised worker guidance/history and command/worker stop, and completed offline/reopen screens. The independent terminal and attachment picker/paste/drop/queue-edit stages also passed. Real-systemd plain apt replacement, offline adapter/login-state initialization, and the ten focused MCP/sandbox fixtures against the extracted archive passed. This is not real model, physical-desktop or all-planned-functionality qualification. See [platform limits](../cortex-workspace/platforms.md).
- Native journey result, 2026-11-16: against a fresh dev build (desktop binary SHA-256 `123c7a2e317d210d9f1afabcfd88cefb15b8bda1d6db561648b89b75cefab0ea`) the complete journey ran to its end on X11 (120 screen audits) and on headless Mutter (116 screen audits). No screen audit failed, every process ended as expected, no core was left, and every requested window close (11 on X11, 10 on Wayland) logged exactly one `terminated_by_api`. Both runs exit 1 for the same three failing steps, which are product behavior and are not loosened: `review_dialog_closed` (after Request changes and Send and reopen the focus lands on the page body, and the button that opened the dialog is no longer in the page), `worker_stop_did_not_complete` (the Stop worker dialog stays open for 15 seconds with no refusal shown, no request recorded in the store and the worker still running, with a real pointer click and with the accessibility action, on a held worker and on `stop-siblings`) and `worker_command_stop_not_offered` (a command a worker runs through the gateway is alive, with its start recorded in the store, while the worker page says "No activity recorded yet." and offers no Stop command). `not_applicable`: task worktrees, attachments, and the voice round trip (the build's artifact directory has no `voice-model/` and no `voice-fixture.wav`). The harness previously reported the same recorded `terminated_by_api` per close as a failure; that count is now accepted only per requested close. The page's interface face is Noto Sans Variable and its code face Cousine; the audit that found the check-row command text in the system's bare `monospace` led to the CSS fix in `packages/workspace-ui/src/workspace.css`.
- Not run or not verified: the different-OS-user peer check of the service, a physical desktop/GPU or microphone baseline, real account/model workloads, the GitHub release workflow (manual runs only, production on `main` and dev prereleases on `dev`), and a direct host native build, which is not a supported route. Record each concrete blocker; do not install development packages on the host to run it.



#### Opt-in rendered baseline

From the checkout, use the exact desktop, service and fake peer binaries from one existing Dev build and pass that directory as `--artifacts <build>/artifacts`; `check-rendered` does not choose a build. `--only baseline` takes a fresh task from draft through its first coordinator question. Omit `--baseline yes` to run those same actions without the observer. This focused no-paid X11 check is not a complete journey series or the installed real-input gate. To instrument the same window during the longer lifecycle, use `--only lifecycle --baseline yes`; that stage keeps its audits and checks. In the held-worker scenario, the queued message must survive reopening the window and return to the composer on Edit; the reopened composer defaults to immediate delivery, which is checked before pressing Send message now.

A lifecycle failure is not a focused baseline failure or a measurement sample. For the worker-command stop checkpoint, the harness binds the request to the task opened by the fixture. A readiness failure reports whether that task had the request, its handle profile and matching process record, and whether its bound output contained the exact fixture marker. A running command in another profile is not evidence that the scratch payload started.

```bash
umask 022
export PATH="$HOME/.cargo/bin:$PATH"
timeout --kill-after=5 900 scripts/cortex-xtask.sh check-rendered \
  --artifacts <build>/artifacts --only baseline --baseline yes
timeout --kill-after=5 30 node --test crates/cortex-xtask/src/rendered/baseline.test.mjs
```

Both X11 modes use an authenticated private Xvfb. Rebuild older rendered images if they do not contain `xauth`. The baseline adds a root-pixel sampler and English OCR in a separate image. Reuse that image with `--build-image no` after its first successful build. The harness verifies that its private Xvfb accepts the cookie and rejects a client without it. It neither opens the owner's display nor saves screenshots. The original desktop, service and peer are not rebuilt or patched. The observer is off unless explicitly selected.

The first desktop launch connects through a byte-preserving Unix-socket relay. From immediately before Start through the visible coordinator question and a two-second quiet tail, the relay counts every complete desktop `history.page` request and the selected task/execution/decision/result reads plus `product.facts`. A full-refresh start means a machine-wide coherent read entering the real port's `service.capabilities` negotiation; project-only refreshes, subscription recovery's standalone `projects.list`, and individual board reads do not count. This is a start count, not a count of successfully installed snapshots. Each complete one-second bin includes observed zeros; whole-window totals include the fractional tail.

The text-arrival boundary is the first matching, complete history reply for the open task at the desktop-facing relay, not the engine's emit time. OCR locates the known fixture fragment in captured X11 pixels, not a DOM mutation or animation callback. A negative frame before reply arrival is required. The positive and previous negative capture brackets give a latency interval; the reported upper endpoint includes sampling delay. Frame cadence and measured capture/pipe timing are emitted with the run summary. Missing data, invalid clock/frame order, ambiguous coverage or a missing subscription fail the baseline; a zero request count is only qualified in a complete window.

To measure from the fake peer rather than the history reply, add
`--peer-timing yes --build-image no` to the `--only baseline --baseline yes`
command. This is a separate population: it uses the unique
`Post-question coordinator text` fragment, not the repeated progress marker.
The existing local builder image compiles a test library and an X11 pixel sampler.
The sampler targets an eight-millisecond period and records the actual capture interval.
Neither image is pulled and the three retained executables keep their original hashes. The library
is preloaded only into the fake peer, in a loopback-only container with the
checkout stores masked and the same authenticated private display.

The library brackets the successful write of the complete, exact ACP line
with Linux monotonic timestamps. The disposable project's transcript and
attempt binding must agree with that wire session and with the exact desktop
history row for the opened task. The focused baseline resolves the fixture's
store before Start. It verifies a relocated store's anchor and destination or
an archived checkout-local format-12 store naming that exact disposable project.
History provides identity, not the start
time. The pixel bound runs from the previous negative capture's start minus
the write's end (floored at zero) to the first positive capture's end minus
the write's start. Missing, ambiguous or out-of-order evidence fails the
check; observer and sampling overhead are not subtracted. Omit
`--peer-timing yes` for the existing history-reply boundary, or omit both
observer flags for the capture-off control.

For a matched direct-history comparison, use the same desktop, service and fake peer
in both runs and add `--history-delivery pull` or `--history-delivery push` to the
peer-timed command. Both runs must observe the real service advertising
`native.history.follow`. The pull control removes that one method from the
negotiation response. The push arm must receive the fixture row on a dedicated
socket bound to its project, task and execution. The observer checks generation
and forward-cursor continuity, the durable row identity and the first visible
pixel bracket. A racing text-bearing pull reply or a private marker on the
general notification stream fails the matched comparison.

The result includes every desktop RPC grouped by method, private frame bytes,
rows, scope, resyncs and the source of the first visible fragment. A service
built with `test-observations` also reports its cumulative projection counters
through the last delivered frame. Empty projections after that frame have no
wire receipt. For independent SQL counts, compile
`crates/cortex-xtask/src/rendered/baseline-sql.c` against the bundled SQLite
header and link the service binary for a separate counting run using
`cargo rustc -p workspace-service --bin workspace-service --release --locked --offline -- -C link-arg=/absolute/path/sql-count.o -C link-arg=-Wl,--wrap=sqlite3_open_v2`
with the same build environment as the timing service. The observer reports
read-only statements returning columns, total statement starts and row
callbacks across all service-process rusqlite connections within its monotonic
window. These counts include SQL executed for pushes and ordinary requests.
Physical disk reads, other processes and work outside the window have separate
measurement boundaries. Ordinary service binaries report `uninstrumented`;
run the latency comparison on those unchanged executables.

## What automated evidence cannot close

The no-paid automated suite cannot reach a paid engine and does not establish rendered GUI behavior. A rendered desktop check must inspect the actual window and relevant behaviors; CLI output, logs or simulated render-walks alone are not GUI evidence. Each probe or GUI observation supports only the exact surface exercised.


## Settings-only routing and profile deletion checks

For routing/settings changes, run the applicable focused Rust tests (`cargo test -p workspace-service --test routing_management --test settings_view --test defaults_profiles`, `cargo test -p cortex-owner-tools`) and the complete unfiltered routing/profile integration tests. Automated tests do not prove production migration or installed GUI reachability. Production migration is a separately authorized config-only operation: inspect current revision, preview candidate, review preservation/diff and digests, obtain consent, apply against that exact revision, then verify resulting settings and backup/rollback evidence. Never mutate production during package verification. Paid qualification is not requested by default and, if requested, requires a named mode and explicit owner-selected route; do not silently select a substitute.

Quota settings changes additionally run the complete unfiltered `workspace-service` and `cortex-core` suites. They cover exact arbitrary identities/labels, conservative missing/unmapped mappings, ambiguity refusal before IO, project precedence, shuffled catalogs, menu/selection agreement, expiry, explicit candidate migration and snapshot round-trip. Keep existing authentication/CLI zero-cost/TTL/negative-cache tests; no global owner-template injection, skips or deselection. Run the documented plugin `ci`, `typecheck`, `test:config`, `test:settings` and `test:client-bundle` sequentially for typed quota controls. Package payload stamping and final whole-suite verification remain separate downstream steps; these source/component checks establish neither live quota evidence nor rendered host reachability.

## Isolated test environment

`test-fast` already runs every step under a private scratch `HOME`/`XDG_*`. For a
targeted command, create private owned mode-0700 scratch `home`, `config`, `state`,
`cache` and `tmp` directories outside every Git repository, set `HOME`,
`XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` and `TMPDIR` to them before
starting the process, and run it under `timeout`. The former Python launcher
(`cortex_test_isolated`) and the qualification-binding checks that depended on it
were removed. Do not change `HOME` after a process has started. After all edits,
sequentially stamp, check the package (`scripts/cortex-xtask.sh package check`), check
profiles and run the affected suite. Runtime independent review and current-artifact
final verification remain separate from these worker checks.

## Executable check declarations and Review

Use fake engines and disposable stores for this slice. Run focused commands sequentially:

```bash
umask 022 && timeout 900 cargo test --locked --offline -p cortex-core --lib worker_checks
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --lib recovery_tests
umask 022 && timeout 900 cargo test --locked --offline -p workspace-service --lib evidence_tests
npm --prefix packages/workspace-ui run typecheck
npm --prefix packages/workspace-ui test -- test/owner-review-flow.test.tsx test/real-port.test.ts
```

The service journeys need a current debug `workspace-service` binary. Availability probes use the same verification launch seam, not a host-side PATH guess; a probe is never a test result. Coverage includes missing programs, literal wrapper arguments, project-private tools, legacy manual items, policy exclusions, exact reruns, output, timeout, stale source and incomplete evidence. These fixture checks do not establish installed-desktop rendering, real screen-reader behaviour or paid engine qualification.

## Orchestration timing and developer wire-trace checks

The timeline (`cortex_timeline`), trace viewer (`cortex_trace_view`) and developer
wire-trace tools were Python-era diagnostics. They were
removed on 2026-11-16 without replacement, so orchestration timing and wire traces
are not observable through a supported tool today; report such a check as not run
with that blocker instead of inferring a result. The Rust scheduler, completion and
gateway suites (`cargo test -p cortex-core`, `-p cortex-engine`, `-p workspace-service`)
remain the no-paid regressions for early review and digest caching.

After documentation edits, regenerate the package hash and check it sequentially:

```bash
scripts/cortex-xtask.sh package stamp
scripts/cortex-xtask.sh package check
umask 022 && timeout 1500 cargo test --locked --offline -p cortex-xtask
```

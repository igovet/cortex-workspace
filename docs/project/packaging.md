# Packaging, onboarding, and diagnostics

> Status: migrated from the former ACP reference. Statements were not re-verified line by line against source in this pass; claims without a source path are unverified until reviewed.

This page covers how a local checkout becomes a runnable Cortex Workspace service:
install, pinned versions, first-run setup, diagnostics and uninstall.

## Install

There is no separate "install" step for a checkout. The service is the Rust `workspace-service` binary built from this checkout; the product contains no Python and needs no interpreter at runtime:

```
umask 022 && ~/.cargo/bin/cargo build --locked --offline -p workspace-service -p cortex-owner-tools
```

Startup schedules the owned pinned-adapter download and native-account setup in a background thread.

Worker role instructions are maintained in canonical `skills/worker-*/SKILL.md`
sources and composed with shared protocol text. The package no longer includes
redundant `agents/*.toml` worker profiles or generated copies under
`agents/references/`; `profiles.json` maps role entries to Markdown sources, and
`scripts/cortex-xtask.sh profiles check` validates generated
instruction artifacts. The package ships five base profiles and the competency
modules.

### Launch-time environment variables

| Variable | Used by | Status |
|---|---|---|
| `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` | the runtime and everything built on it (connections, catalog, user defaults) | ACP path, stays |
| `CORTEX_OBSERVATION_DIR` | the runtime/diagnostics logging sink | ACP path, stays |
| `CODEX_HOME` | Native codex-acp/codex CLI isolation directory | ACP path (isolation) |

## Local desktop Debian builds

Run either script from any working directory (the Rust toolchain from `rust-toolchain.toml` and Docker, or Podman,
must be available; the container downloads its locked build dependencies).
These build-time dependencies are not copied from the host. The source snapshot
resolves Rust workspace members from the root `Cargo.toml` (including member
globs and exclusions), rather than maintaining a separate crate list. It copies
`Cargo.lock` unchanged and includes SQL schema assets used by the Rust core.
Missing or linked member manifests fail before the container build; hidden
files, symlinks and dependency/build caches remain excluded:

```sh
./scripts/build-dev-deb.sh
# Use Docker without writing or reading the shared builder tag:
./scripts/build-dev-deb.sh --private-builder-image
./scripts/build-prod-deb.sh --jobs 6
# Optional container engine:
./scripts/build-dev-deb.sh --engine podman
```

The production wrapper sets `umask 022` and puts `$HOME/.cargo/bin` first in its build environment.
Both wrap `cargo run --locked -p cortex-xtask -- build-deb` (the `cortex-xtask build-deb` driver; `--release`, `--local-release`, `--ci-dev` and `--resume` are reserved by the wrappers) and print the final absolute
archive paths. Copies and their build manifest land in the git-ignored
`.workspace-build/local-dev/build-*/` or `.workspace-build/local-prod/build-*/`.
Each build retains its input snapshot and artifacts under `.workspace-build/build-*/`. Local builds reuse a Cargo target directory, registry and npm downloads under `.workspace-build/.cache/`, separately for each channel and builder image. The running container locks its cache. Unchanged source files retain their Cargo timestamps after byte and mode checks. Each invocation reinstalls the locked npm dependencies and creates a fresh archive and version. Official builds use a cache inside their own build directory. The default Cargo job count follows available CPUs up to six. Use `--jobs N` to override it.
Each invocation uses a fresh build directory; channel flags and `--resume` are
reserved by the wrappers. Other builder arguments pass through unchanged.

`--private-builder-image` is an opt-in for local Dev builds with Docker and
BuildKit. It loads the builder into the local image store without assigning the
shared builder tag and uses the validated image ID for inspection and launch.
It does not delete the image ID: another invocation can produce identical image
content. Without this option, builds still publish the shared builder tag used
by the rendered checks. Podman, CI Dev and release builds retain their default
behavior and do not accept this option.

Dev uses the ordinary local dev channel. Prod explicitly selects
`--local-release`: a **non-official release-channel build for owner manual
testing only**, refused in GitHub Actions. Its manifest records
`local_release: true` and `owner_handoff_eligible: false`. Rust compilation and
Debian packaging accept exactly `local-owner-test` or `github-main-clean` for
release builds; missing or other authorization values fail. Local production
archive versions end in `.local`, which the unchanged GitHub publisher rejects.
The owner runs the prod wrapper explicitly; it neither publishes
nor installs anything. It uses production package/service/state identities:
installing it can replace an existing production package, so test only in a
disposable environment. The official `--release` clean-main GitHub gate is
unchanged. These scripts do not replace the installed desktop
handoff gate below; pass `--check-installed --prior-archive /absolute/path/to/prior.deb`
to run it after building. Both dev and release channels are supported by the gate.
A local-release build remains non-official even after passing it.

### Build output hygiene

Every successful `build-deb` (and so each wrapper run) ends by keeping only the
newest two `.workspace-build/build-*` directories per channel (`dev`, `release`,
and `incomplete` for builds without a manifest) and the newest two
`.workspace-build/.cache/<channel>-<image>` caches per channel; a removed build
also takes its `local-dev/` or `local-prod/` copy. It prints each removal and the
total freed on stderr, and a hygiene failure never fails the finished build.
An interrupted publication can leave a complete `build-*` copy under
`local-dev/` or `local-prod/` after its top-level pair is gone. Cleanup
catalogues only copies with a supported-channel manifest and its archive as a
regular, non-symlink file. A Release handoff directory named after the first
16 hex digits of its archive digest must match the digest in its manifest.
The publication directory may also contain the archive checksum and signature. These copies share the per-channel newest-two
budget with top-level builds and use the same installed, lock, container and
age guards. Unknown evidence directories and incomplete copies are ignored. A
top-level build is counted once, and its known local copies are removed with it
when the publication contains only recognized package files.
Never removed, whatever their age: the build in progress (`build-deb` holds an
exclusive `flock` on its build directory for the whole build), any build or cache
a running Docker or Podman container references (its `container.cid`, or a
bind-mount source), the build holding the exact archive of an installed
`cortex-workspace` or `cortex-workspace-dev` package (`dpkg-query`), the current
build's cache, and a Dev build whose `local-dev` copy may be in use while another
process holds the `local-dev` lock. `--keep-builds N` changes the count (`0`
disables it). Run the same cleanup on demand, or preview it:

```sh
scripts/cortex-xtask.sh clean-builds --dry-run
scripts/cortex-xtask.sh clean-builds --keep 2
```

A container engine that lists running containers but cannot be inspected in time
refuses the cleanup rather than guessing. Cargo's own `target/` directory is never
cleaned automatically. Reclaim it explicitly when needed, for example
`cargo clean --profile dev` (debug artifacts), `cargo clean --release`,
`cargo clean -p <crate>` (one package), `cargo clean --doc`, or plain `cargo clean`
(everything; the next build is a full rebuild).

## Manual Workspace releases

Once `.github/workflows/workspace-desktop-release.yml` (named **Workspace release**)
is present on the default branch `main`, GitHub Actions shows its **Run workflow**
button. Pushes never publish automatically. The workflow has three jobs: `build` (the
`.deb`), `android` (the APK) and `publish`, which needs both and creates one release.

1. Open Actions → Workspace release → Run workflow.
2. Choose branch `main` for production or `dev` for development, then start.
   Other branches and tags are refused; there is no independent channel input.
3. Download the package, the APK and their SHA-256 sidecars from the resulting release.
   Production releases must also include the desktop `.deb.sha256.sig`.
   Main publishes `cortex-workspace_<version>_<arch>.deb` and the release-channel APK
   under `v<debian-version>`, explicitly Latest. Dev publishes
   `cortex-workspace-dev_<version>_<arch>.deb` and the dev APK under
   `dev-v<debian-version>`, marked prerelease and never Latest. Both artifacts and their
   `.sha256` files are attached to the one release.
4. Install dev manually with `sudo apt install ./cortex-workspace-dev_<version>_<arch>.deb`
   after replacing the placeholders with the downloaded filename. Dev has no
   in-app updates. Its separate package, launcher, service and state can coexist
   with production; native engine accounts remain shared in the owner's HOME.

GitHub shows both channels in one repository release list. The production
updater reads only `/releases/latest`; dev prereleases do not replace it.
Existing tags are not overwritten; lookup failures other than HTTP 404 stop
publication. Runs of the same branch are serialized without cancellation.
Publication grants contents-write only to the publish job through GitHub's token.
The `android` job runs `scripts/build-android-apk.sh` (`--release` on `main`, the dev channel on `dev`) on an Ubuntu runner with JDK 17 and the Android NDK of the runner image. It needs repository secrets `ANDROID_KEYSTORE_BASE64` (the keystore, base64) and `ANDROID_KEYSTORE_PASSWORD`, and optionally `ANDROID_KEY_ALIAS` (default `cortex-workspace`); without the first two it fails closed before building, so no release is published. Create the keystore once with `scripts/build-android-apk.sh --init-signing`, which prints these names; an app update installs over an existing one only when signed with the same key. The keystore is removed from the runner after the build, and the job checks the APK against its SHA-256 file. The workflow has not yet been exercised on GitHub, and the Android job has never run.

### Desktop update signing

Before the first production release, initialize the owner key from the checkout:

```sh
public_key=$(scripts/cortex-xtask.sh update-key init) &&
  printf '%s\n' "$public_key" > packaging/update-signing/release-ed25519.pub
scripts/cortex-xtask.sh package stamp
scripts/cortex-xtask.sh package check
```

The command prints only the public key. Commit only that public key and the
refreshed package identity. The private Ed25519 seed is generated once, never
overwritten, and stored at
`~/.config/cortex-workspace/update-signing/release-ed25519.key` (0600, in a 0700
directory). An absolute override via `CORTEX_UPDATE_SIGNING_KEY` must point
outside the checkout with the same permissions. Keep a protected offline backup;
never copy the private file into Git or print it.

To sign and verify a local desktop archive without publishing anything:

```sh
scripts/cortex-xtask.sh update-sign /absolute/path/to/cortex-workspace_VERSION_ARCH.deb
scripts/cortex-xtask.sh update-verify /absolute/path/to/cortex-workspace_VERSION_ARCH.deb
```

Signing creates the standard `.deb.sha256` if absent, checks it against the
exact filename and archive, then writes a raw 64-byte detached signature to
`.deb.sha256.sig`. Verification uses the embedded public key by default. The
optional `--public-key FILE` is for separately trusted keys (for example,
disposable signing fixtures); it cannot change what the application trusts.

The optional [local package helper](../../scripts/cortex-install-local-deb-provisioned.template)
extends an existing machine authorization for `/usr/local/sbin/cortex-install-local-deb`.
An administrator keeps the original root-owned executable at
`/usr/local/libexec/cortex-install-local-deb-release` and sets
`/etc/cortex-workspace/local-dev-build-root` to the absolute local Dev build directory.
Install the reviewed helper as root at the previously authorized path. The helper
delegates Release to the original executable. For Dev it reads the archive as
the invoking user, verifies its signed checksum against a private staged copy,
checks the Debian package name, version and architecture, and passes that copy
to apt. The trusted Ed25519 key comes from the installed Release. The
[Dev installation procedure](verification.md#standalone-cortex-workspace-desktop)
uses the existing sudo authorization for this helper.

For the production workflow, set the repository's Actions secret
`UPDATE_SIGNING_KEY_BASE64` before a future manual `main` run. Feed the raw seed
through stdin rather than pasting or logging it:

```sh
base64 -w0 "${CORTEX_UPDATE_SIGNING_KEY:-$HOME/.config/cortex-workspace/update-signing/release-ed25519.key}" |
  gh secret set UPDATE_SIGNING_KEY_BASE64
```

Grant workflow-write access only to trusted maintainers; control of the signing
secret permits signing arbitrary updates. The signing step runs only on
`main`, decodes the secret under `umask 077` in a private runner-temp directory,
removes it on step exit, and stops before publication if the secret is absent,
invalid or does not match the embedded key. Dev remains manual and does not
require this signing secret. No release has been published to qualify this path.

A missing public key prevents in-app release updates. To rotate a key after
loss or compromise, create a new key at a separate private path, replace the
public key, restamp and rebuild, and replace the CI secret. Installed builds
trust only their original key; distribute the new build by an independently
trusted manual channel rather than expecting those installations to accept a
signature from the new key.

### Local builds of both installables

`scripts/build-local.sh [desktop|apk|all] [--release] [--debug-apk]` builds the desktop package (`build-dev-deb.sh`, or `build-prod-deb.sh` with `--release`) and/or the APK (`build-android-apk.sh`), desktop first, and prints each path. `--debug-apk` signs with Android's debug key so no keystore is needed. `scripts/build-android-apk.sh [--release] [--debug] [--all-abis] [--init-signing]` writes `.workspace-build/android/<package>_<version>_<arch>.apk` and its `.sha256`; its prerequisites and signing variables are in [platforms](../cortex-workspace/platforms.md#android-build-prerequisites). A debug APK was built on the development machine; installing any APK on a device has not been verified.

## Installed desktop handoff gate

For explicitly designated Workspace work, the
[in-app desktop package profile](verification.md#in-app-desktop-package-qualification)
can run this gate against its own fresh local build. The profile does not
qualify a different or later archive for handoff.

A successful build or extracted-binary check is **not** permission to hand the
archive to an owner. First run the [installed real-input gate](verification.md#installed-desktop-real-input-gate).
Use its `--close-cycles 3` option when changing native rendering or shutdown:
every clean/upgrade phase must close and reopen repeatedly, while the independent
service stays available and native allocator/crash diagnostics remain fatal.
The Linux view keeps compositing available and terminates its own WebKit web
process only after guarded, acknowledged closure. Software-display success is
not real-GPU performance evidence.
The exact archive must pass on both X11 and Wayland after clean installation and
ordinary `apt install` upgrade from the previous owner archive, unless the owner explicitly directs skipping upgrade for Dev. That Dev-only mode still requires both clean display scenarios and records `clean_only_accepted: true`, `upgrade_requested: false` and `accepted: false` on success. It does not establish upgrade or release eligibility. Run sequentially:

```sh
scripts/cortex-xtask.sh build-deb --check-installed --prior-archive /absolute/path/to/previous-owner.deb
# Or check an already-built, unchanged archive:
scripts/cortex-xtask.sh installed-gate --archive /absolute/path/to/candidate.deb --prior-archive /absolute/path/to/previous-owner.deb --evidence .workspace-build/installed-new
# Explicitly authorized Dev-only clean installed check:
scripts/cortex-xtask.sh installed-gate --archive /absolute/path/to/candidate.deb --upgrade skip --evidence .workspace-build/installed-dev-clean
# Release channel (both candidate and exact prior archive must be cortex-workspace):
scripts/cortex-xtask.sh installed-gate --channel release --archive /absolute/path/to/candidate-release.deb --prior-archive /absolute/path/to/previous-release.deb --evidence .workspace-build/installed-release-new
```

The evidence path must not exist. Keep its complete output and `result.json`;
`accepted: true` (or `clean_only_accepted: true` for the explicitly authorized Dev exception) must bind to the SHA-256 of the actual archive handed over.
The builder records `owner_handoff_eligible: false` without this gate.
A failed, incomplete or single-display run never qualifies. The harness requires
Docker. `--channel dev` (the default) checks `cortex-workspace-dev`; `--channel release`
checks `cortex-workspace`. Mixed-channel archives are rejected before any container
launch. Both use the same four scenarios and all existing real-input checks, with
channel-specific service, socket, store, config and state paths. Release checks run
only inside disposable containers, never against the installed production app.

Every scenario seeds synthetic orchestration files before installation. They contain
six profiles, active `default`, and an exact user-default coordinator route with
`thought_level: medium`, not real accounts or secrets. The gate compares byte and
semantic SHA-256 values after install, before/after upgrade where applicable, and
after the first GUI launch. Settings must render the six profiles with `default`
active and the coordinator model and effort, including with an unreadable registered
project. The synthetic files are retired only after those checks, before unrelated
fake-engine journeys. No workflow publication or host installation is performed.

### Upgrade quiescing

Both channels share the `preinst`, `prerm`, `postinst` and `postrm` templates in `packaging/debian`. On `upgrade` (the new package's `preinst`, which also covers upgrades from a version whose `prerm` did not hold or stop the service) and on `prerm upgrade|failed-upgrade`, each reachable user manager's unit is first **held** with a runtime mask (`systemctl --user mask --runtime <unit>`, a `/dev/null` link under `$XDG_RUNTIME_DIR/systemd/user`), then stopped gracefully before dpkg replaces `/usr/bin/<service>` and `/usr/lib/<package>/runtime`: the service's SIGTERM stop refuses new dispatch and drains, so no command supervisor is spawned from a half-replaced executable. While the hold stands, every start request is refused by the user manager: an open desktop window that lost its socket (the desktop runs `systemctl --user start --no-block <unit>` when it cannot connect), a queued start job (the stop cancels it) or a login. So no intermediate instance can recover tasks and dispatch workers during unpack only to be stopped again at configuration. The stop runs whether or not the unit was active; an instance that is `active`, `activating` or `reloading` is recorded as a root-only marker `/run/<package>/upgrade-active/<uid>.<unit>`, and each hold as `<uid>.<unit>.held`; a later script that finds the unit already held or stopped keeps the markers. A unit the owner masked themselves is not held and its mask is left alone. `postinst configure` (and `abort-upgrade`) lifts each hold (`unmask --runtime`) and then `start`s exactly the marked instances: start, not restart, because nothing could start the unit while it was held, so an instance a desktop window started after the lift already runs the new files and exactly one invocation recovers tasks. An instance stopped without a hold (by the `prerm` of an earlier version) is `restart`ed, the others are `try-restart`ed, and the markers are deleted. When the new `preinst` or the unpack fails, the new `postrm abort-upgrade` lifts the holds and keeps the stop markers, so the previous package's `postinst abort-upgrade` starts the instances that were running. A hold and its markers live under `/run`: if dpkg is interrupted before configuration they last until the user manager's runtime directory or `/run` is cleared (logout without linger, or reboot) or until `dpkg --configure -a` runs `postinst`. The first upgrade from a version without the hold leaves one short window between the old `prerm` stop and the new `preinst` hold; an instance started in it is stopped by `preinst` and restarted by `postinst`. The running service observes the hold itself: engine and command scopes are bound to the unit (`BindsTo`), so the user manager refuses them while it is masked, and until the stop arrives the outgoing service waits out the hold instead of starting sessions. It checks for the `/dev/null` link of its own unit before each session start and retries a start whose scope was refused as masked without recording a start failure, so the hold consumes no start retry, recovery attempt or engine fallback; the stop ends the wait like any service stop and the new service recovers the work (see [starts during a package upgrade hold](../features/recovery-and-replacement/index.md#starts-during-a-package-upgrade-hold)). Every user-manager call is bounded by `timeout` and failures are ignored, so an unreachable manager never fails the dpkg transaction. Removal and deconfigure behave as before: the unit is stopped without a marker or hold. The installed gate's `check-systemd` same-version reinstall requests a desktop-style start (reload, then `start --no-block`) every 100 ms throughout the replacement and requires at least one refusal, exactly one new invocation, which began when dpkg reported the package `half-configured` or `installed`, and no hold or marker left afterwards (`upgrade_holds_start_requests_until_configure`); it then runs the installed `prerm upgrade`, `postrm abort-upgrade` and `postinst abort-upgrade` directly and requires the held unit to refuse a start, the hold to be lifted without a start, and one start by `postinst` (`aborted_upgrade_lifts_hold_and_resumes`). These results remain unqualified until that gate runs on an archive with these scripts.

### Native service startup

The service sets `CARGO_BUILD_JOBS` and `CMAKE_BUILD_PARALLEL_LEVEL` to half of the machine's CPUs (at least two) when the owner has not set them, before it starts anything, so every engine and task command inherits a bounded build parallelism; the owner's own value always wins. Both shipped user units run the controller with `MemoryHigh=80%`, `MemoryLow=1G`, and `OOMPolicy=continue`. With `ManagedOOMPreference=omit`, a supported `systemd-oomd` excludes the controller cgroup from eligible candidates under memory pressure when the monitored ancestor and cgroup ownership permit it. The controller runs at normal CPU and disk priority. Supported engine launches use sibling transient scopes. Each supervised task command (builds, tests, renders) also runs in its own transient user scope with `MemoryHigh` 60% and `MemoryMax` 75% of RAM so only that command is throttled or OOM-killed (the unit keeps `MemoryLow=1G`); a runtime-run verification command, which `systemd-run` cannot wrap because its Landlock ruleset is entered in `pre_exec`, gets a budgeted transient `cortexverify<pid>x<n>.slice` (70% of RAM per command, 80% across all, see [host memory and heavy commands](../features/task-lifecycle/index.md#host-memory-and-heavy-commands)); the service's SIGTERM stop kills those slices first, is bounded to 20 seconds with one logged line per stage, releases its runtime within 2 seconds and exits by itself at 25 seconds at the latest, inside `TimeoutStopSec=30s` (see [stop stages](../features/task-lifecycle/index.md));  the controller's `KillMode=control-group` still applies on service stop. `MemoryHigh` triggers kernel reclaim in the controller cgroup. Kernel OOM behavior is independent of the userspace eviction preference. Each supervised command scope also gets `CPUWeight=20`, nice 10 and the idle disk class (inherited by everything the command starts), so builds and tests yield to the service and the session (the disk class takes effect where the block device scheduler honours I/O priorities, BFQ). `IOWeight` is not set: a user manager is not delegated the `io` controller. Each store connection thread and each owner read (project facts, task workers and results, conversation pages and the projection poll, settings, repository inspections) raises its own thread back to the session default (`crates/cortex-core/src/io_priority.rs`), restoring the lower level afterwards on a pooled thread so no task process inherits the raised one (a safeguard should the unit ever run at a lower level), so a busy rotational disk cannot starve a project read behind default-priority processes. At most two saved-facts reads of one project run at once; a stalled read keeps its slot until the filesystem answers and later retries wait for it rather than adding blocked threads. Both shipped user units invoke `workspace-service <allowed-root> <runtime-root>` (the installed binaries `cortex-workspace-service` and `cortex-workspace-service-dev`, allowed root `/`). The runtime root is a trusted absolute source checkout or this channel's installed `/usr/lib/<package>/runtime` directory. The only other accepted forms are the one-argument MCP relay and the internal maintenance-worker mode: the former three- and five-argument forms, `--fixture-launcher`, the retained/legacy ACP child and `CORTEX_WORKSPACE_NATIVE=0` were removed with the Python runtime. Binding the socket and serving native operations requires no interpreter or helper files, and the `.deb` depends on no `python3` and ships no `src/` or `.py` files. Native setup/login bundle discovery and Node voice assets derive from the trusted runtime root. Requests that only the former Python helper could answer are refused with `config_api_unavailable` or their native refusal code, never forwarded. See [the startup boundary](../cortex-workspace/local-task-execution.md#python-independent-native-service-startup). The installed-archive real-input gate above remains mandatory before handoff; source/socket tests do not establish rendered desktop or installed-upgrade results.

## Offline Workspace engines

The package content identity (`package-identity.json`, written by `scripts/cortex-xtask.sh package stamp` and validated by `package check`) covers the exact shipped runtime file set listed in `runtime-payload.json` (`scripts/cortex-xtask.sh runtime-payload list`). That set contains no Python and no `src/` tree. Changing a payload file requires restamping before packaging. The set includes the one script `scripts/expect-failure.sh`, the assertion helper of a test-first baseline plan node, installed beside the rest of the runtime payload so workers in projects without a `scripts/` folder can run it.

Both Debian channels bundle the qualified adapters, their dependency tree and Node
under `/usr/lib/<package>/engines`. The container installs using the committed
`packaging/engines/package-lock.json`, verifies each required native component,
and checks Node's committed archive checksum and equality with the builder's Node.
The package build fails if any inventoried file is missing or modified, or the
lock differs from `pinned-dependencies.json`. Nodejs/npm are not Debian dependencies.

Discovery uses only the bundle belonging to this runtime's channel, prefers it to
user npm installs, and retains canonical-path install verification and exact instruction
registration checks. The Codex patch is already prepared in private connection
state and links read-only dependencies; nothing writes under `/usr/lib`.
Same-version connections may relocate to the bundle, but never downgrade.
A working bundle makes the optional npm updater a no-op. Checkout installs retain
the existing bounded optional npm download; absent npm stays idle.
Native accounts remain in `~/.codex` and `~/.claude`, never copied; OpenCode
remains optional. Installation without network does not make model use offline.

The desktop service and Settings use the same read-only setup observation.
The global setup lock serializes the background pass. Transient progress is
shown only while the installer holds the lock for that specific engine.
If the pass stops with a transient receipt still on disk, Settings shows it
as interrupted. Settings keeps the last outcome, and shows the stage and a
safe diagnostic when available, alongside the separate current adapter and
connection state. The desktop banner clears when the next read finds no active
phase. Task launch warnings come from the affected execution. An earlier setup
failure does not block an otherwise usable route.

[Licence inventory and owner distribution-risk decision](bundled-engine-licenses.md).
The no-paid real launch check is:

```sh
scripts/cortex-xtask.sh check-bundled-engines --archive /absolute/path/to/package.deb
```

It prepares apt libraries in a clean Ubuntu 26.04 image, then installs the archive
in a new `--network none` container with no system Node/npm. As a normal user it
uses real discovery, registration, install resolution, EngineProcess and ACP
initialize, checks native binaries' versions, and verifies the root-owned bundle
remains unchanged. No login, session/new, model prompt or paid call is made.
This does not qualify sandbox policy, systemd startup or rendered desktop behavior.
For [Marketplace desktop qualification](verification.md#mcp-marketplace-qualification-matrix),
run this Docker-backed gate separately with
`bash scripts/qualify-dev-deb.sh package-engines --archive /absolute/path/to/cortex-workspace-dev_...deb`.
Pass its evidence directory to Marketplace smoke and drive with `--bundled-evidence`;
they verify the receipt for the exact Dev archive instead of running the gate again.

## Built-in Workspace MCP servers

The Dev and release Debian packages include codebase-memory-mcp and Playwright
MCP with its own Chromium headless shell. The builder uses the
[MCP asset pins](../../packaging/engines/mcp-pins.json), verifies the downloaded
archives before extraction, and records the staged files in the bundle manifest.
Playwright and its JavaScript dependencies use the existing integrity-locked npm
bundle. Neither tool downloads a browser or server at first launch.

Under Settings → Orchestration → MCP servers, both appear as built in at machine
and project scope. Their grants and enable state are locked. Old registry
entries and project overrides with those names cannot replace the bundled
versions. Cortex indexes each session's checkout in that attachment’s private cache before the worker starts, so a worker needs no project discovery or indexing calls; the attach-time index is bounded to 10 seconds and a failed or late index never withholds the tool for any worker, read-only included: it is recorded as a `NATIVE_CODE_INDEX` event and the runtime then indexes on demand in the background once the worker's connection is up. CBM prefers the validated per-user runtime directory, which avoids socket paths beneath checkout ancestors the daemon refuses. The bundled indexer uses attachment-private Git discovery excludes to skip protected inputs without editing project or owner settings. A tracked or overridden input can still fail closed under Landlock. If publication aborts, the availability flag describes the previous index, not a new one. Automatic preparation and explicit indexing report the bounded stage and, when matched to unambiguous journal evidence for that project and attempt, the sanitized cause. Runtime index calls (on demand and after the worker's writes) never queue for the server: they take it only while no worker call is running or waiting and give up at their bound, so a worker's own calls always go first. A worker holds no indexing tool or project write grant unless it may index itself. The proxy supervises the server: if its process dies or a call hangs past 300 s, it is restarted transparently (the worker's own `initialize` is replayed, the checkout is indexed again and the failed call is retried once), at most three times a minute, and each restart is recorded as a `NATIVE_EXTERNAL_MCP_RESPAWN` event. A fenced or revoked connection is never restarted.  codebase-memory-mcp is pinned at 0.13.0; its `search_code` still needs the host's shared `/tmp` for scratch, so it stays ungranted, and no mutating or project-deleting tool of the server is ever granted. A source or standalone ACP launch without the Workspace bundle still
uses its owner-configured registry. See [MCP settings](../configuration.md#mcp-servers-for-cortex-and-workers)
for configuration and the normal containment boundary.

Execution workers in linked checkouts and read-only assignments can use
the bundled Playwright server with a reduced tool list and local origin
filters. Route options describe eligibility. The worker session reports
which servers actually started and any startup refusals.

## Bundled Code language servers

The Linux desktop packages (Dev and release) stage rust-analyzer **2026-11-16**,
typescript-language-server **4.4.0** and TypeScript **5.9.3**. The build
uses [the language-server pins](../../packaging/engines/lsp-pins.json) and
validates the staged bundle. The installed service does not download a server
on demand. Workspace Dev accepts optional absolute executable paths
(`rustAnalyzerPath` and `typescriptLanguageServerPath`) in local machine
settings; these are not remote settings and are not release overrides. See
[Code language tools](../cortex-workspace/ide-and-git.md#language-tools).

## Pinned dependencies

`./pinned-dependencies.json` is the single manifest for:

- this package's own portable contract version;
- each supported engine adapter's pinned version, the current qualified
  adapter (codex-acp 2.6.0, whose `@openai/codex` dependency is `^0.166.0`;
  claude-agent-acp 0.107.0). Settings' **Download engine** and the background
  updater both install exactly this pin; see
  [codex-acp-adapter.md](../features/codex-engine/index.md) and
  [claude-agent-acp-adapter.md](../features/claude-engine/index.md) for the
  verified-digest install-record mechanism and the other qualified versions.

The owner tools read the manifest during first-run setup (portable contract version and manifest schema) and refuse on a mismatch with a concrete stderr message. No interpreter floor exists. `scripts/cortex-xtask.sh check-pins` verifies the reviewed
Rust/CLI dependency pins without a build or network.

## First-run setup

`scripts/cortex-owner-tools.sh` (the `cortex-owner-tools` binary) has independent, idempotent, non-destructive steps (`status` only reads). Every command prints one JSON document with sorted keys; a refusal prints `error: ...` on stderr and exits 1:

```
scripts/cortex-owner-tools.sh status
scripts/cortex-owner-tools.sh init-storage
scripts/cortex-owner-tools.sh install-engine --engine codex-acp
scripts/cortex-owner-tools.sh add-connection --engine codex-acp
scripts/cortex-owner-tools.sh validate-connection --connection cn_xxxxxxxxxxxx
scripts/cortex-owner-tools.sh pin-route --connection cn_xxxxxxxxxxxx --model gpt-5-codex
scripts/cortex-owner-tools.sh refresh-catalog [--workspace /path/to/project]
```

- **`init-storage`** creates/verifies the owner-private
  `$XDG_CONFIG_HOME/cortex`/`$XDG_STATE_HOME/cortex` roots (`0700`,
  symlink-refusing) and installs the absent default preset (it calls the native settings API's `apply_default_preset`). It never touches
  any project's task database.
- **Default preset seeding.** `init-storage` creates absent `routing.json`,
  `defaults.json` and `mcp-servers.json` files, plus one applied `default` profile in
  an absent `routing-profiles.json` when the working settings match the preset. MCP
  entries are disabled examples (`codebase-memory-mcp`, `playwright`, `vivaldi`),
  not downloaded or launched executables. All paths are `/path/to/...` placeholders.
  See [Default preset](../configuration.md#default-preset).
  An existing file is never replaced. Every Cortex agent start repeats this absent-only seeding.
- **`install-engine --engine ENGINE`** installs the manifest-pinned adapter into Cortex's owned engine root (an explicit opt-in).
- **`add-connection --engine ENGINE`** registers (or reuses) one native-account connection through the
  native settings API (`onboard_connection`, with an explicit opt-in and the current registry revision). It
  never collects or stores a credential: the engine's own login runs entirely outside Cortex.
  The former API-key route is gone: `--api-key-file`, `--api-key-stdin` and `--install-record` are refused with an explanatory error.
- **`add-opencode-connection [--binary PATH] [--name NAME]`** onboards the optional
  OpenCode v2 engine, which is never discovered at startup. Its version probe must run in the
  OpenCode network-less sandbox, which the Rust host does not provide, so it currently refuses with
  `config_api_unavailable` (see the [OpenCode adapter](../features/opencode-engine/index.md#onboarding)).
- **`validate-connection --connection ID`** recomputes one connection's current state (the settings API's `validate` update, revision-checked)
  and prints only its id, engine, state, and qualification flag. It never prints
  credential paths or values.
- **`pin-route --connection ID --model MODEL`** persists an observed catalogue route as the user-default route
  (native catalogue only: the route exists once a real engine session observed it, see `refresh-catalog`). A fresh task's
  first prompt then adopts this default automatically, with no further per-task action.
- **`refresh-catalog [--workspace PROJECT]`** refreshes the model catalogue through the settings API (`route_catalog` `refresh`); it replaces the removed manual `record-observation` step.

## Diagnostics

The Python diagnostics report (`cortex_diagnose`) was removed on 2026-11-16 without replacement. Read-only checks that remain, none of which makes a model call:

```
scripts/cortex-owner-tools.sh status                  # roots, connections, discovered engines
scripts/cortex-xtask.sh check-pins                    # reviewed dependency pins, no build, no network
scripts/cortex-xtask.sh prerequisite-probe            # inventory of native-build prerequisites
scripts/cortex-xtask.sh package check                 # package identity stamp
```


## Retention maintenance

The packaged Workspace service also runs automatic retention without any command: on project activation and then hourly it archives old Done tasks and, unless `automaticArchivePurge` is switched off in Storage, deletes expired closed archives. It touches no active or unclosed task, dirty or unmerged worktree, migration backup or qualification evidence. Settings and defaults: [configuration](../configuration.md#workspace-storage-retention); rules: [storage](storage.md#automatic-workspace-retention).

Old non-archived tasks are removed from Settings > Storage and archive > Clear old tasks (days or UTC date, exact preview, then delete), and unbound runtime tasks with `cortex-owner-tools project-stores purge-unbound` (see [storage](storage.md#tasks-without-a-workspace-binding)).

## Uninstall

`scripts/cortex-owner-tools.sh uninstall` is dry-run by default (prints exactly what
would be removed, deletes nothing). Real deletion needs an explicit
`--remove-user-scope` and/or `--remove-project-store --project PATH`,
together with `--i-confirm-removal`:

```
scripts/cortex-owner-tools.sh uninstall                                   # dry run
scripts/cortex-owner-tools.sh uninstall --remove-user-scope --i-confirm-removal
scripts/cortex-owner-tools.sh uninstall --project /path/to/project \
    --remove-project-store --i-confirm-removal
```

User-scope uninstall removes Cortex configuration and non-project state in
the selected channel. It preserves the channel's home project-store tree.
`--project PATH --remove-project-store` handles a legacy project-local store
after checking its location. A relocated store uses the exact-ID
[owner commands](storage.md#administering-home-stores). These paths are
independent of engine installation, native engine accounts and Git history.

## Model-policy installation and explicit migration

The public policy/model-settings-default.json is an installation-only, schema-validated candidate. It is packaged with the runtime, but runtime routing never reads or merges it. Fresh setup creates only absent settings files with private no-replacement writes; existing, partial, legacy owner settings and saved profiles remain unchanged. The candidate is derived from retained production configuration and observed route policy, not dev/example files. Its portable coordinator preference contains engine/model/parameters, not machine-specific route, connection or account identifiers. Installation is not evidence that production was updated or a live route qualified.

For an existing installation, derive a candidate from owner settings preserving explicit denies, providers, preferences and dormant policy. Run preview, review the diff/diagnostics and source/candidate digests, then apply only with explicit consent and the exact preview revision/digest. The tool verifies a private backup before replacement, verifies new bytes and attempts exact rollback on failure; rollback failure is explicit. Migrate each saved profile separately from that profile's own candidate. Do not apply a working-settings candidate to inactive profiles. Portable coordinator binding is accepted only for one exact currently selectable catalog identity and requested parameter set; unavailable or multiple matches require owner resolution, never automatic substitution.

The former command-line tools for this flow (`cortex_model_policy_migrate preview/apply` and `cortex_routing_preview_check`) were Python and were removed on 2026-11-16 without replacement. Applying a candidate is a configuration mutation and requires explicit owner authorization. The retained narrative below describes the former tools and is history. Apply is a configuration mutation and requires explicit owner authorization. Saved-profile deletion is separate and revision-checked: confirmation identifies the exact profile; cancel changes nothing; deleting the selected profile clears its linkage without resetting materialized settings; deleting the last profile is permitted. Errors preserve profile/settings and require explicit reload before retry.

### Routing-only assertion preview (removed tool)

The former bounded, nonmutating check of current owner routing/default files (`cortex_routing_preview_check`, removed) checked owner-private regular non-symlink files, a bounded allowlisted non-secret routing schema and coordinator/parameter shape; completes only missing fields from reviewed public installation data; asserts preservation and agreement between the migration API and real CLI preview; and verifies exact before/after bytes. It reads only routing/default files, not profiles, registry, accounts or logs. Unknown top-level routing keys refuse this narrow utility rather than being copied into a candidate; the general migration tool retains unknown owner fields and requires a purpose-specific owner candidate. Existing tier/list ordering is retained. The temporary candidate is private and deleted on exit; the output contains full hashes and assertion outcomes, not private identifiers or settings bodies. No apply is performed.

The apply command above holds the owner-private `connections.lock`, creates and verifies a new 0600 backup under `.migration-backups/`, and atomically replaces routing with 0600 bytes. Defaults and saved profiles are outside a routing-only apply. Source or candidate drift requires a new preview. Automatic failure rollback verifies the original bytes; there is no public CLI action for restoring a backup after a successful migration. Such a later restore needs a separately authorized, lock-protected operation with current-source and backup-digest preconditions; do not use migration apply to bypass preservation checks. A preview does not qualify production adoption, live quota labels or an installed runtime/plugin.

### Local build storage

Set `git config --local cortex.buildMount /path/to/mount` to place the local package builder, container scratch, compiler caches and package snapshots on that mounted filesystem. Qualification also extracts there when no ancestor is a project. If the mount is itself a project, Dev uses a private executable runtime directory or `/tmp` for the extracted prefix and checks its available space first. The no-paid suite uses a short private directory outside the project for account fixtures and sockets, with the compiler target on the build disk. Linked worktrees share the repository setting and package store, not local Cargo targets. The old repository-wide Cargo target is left untouched. Local Docker builds reuse a per-channel compiler cache keyed by the builder’s platform layers and runtime configuration. The manifest retains the exact image digest as well. The Dev and Release launchers serialize package builds there and check for 20 GiB of available space before the source copy. `CORTEX_BUILD_MIN_BYTES` sets the reserve in bytes. Use the current checkout's `scripts/with-build-storage.sh` before a direct Cargo or Git verification command. Add `--worktree` for a disposable detached checkout with private Cargo output retired with that run. The archive, peer and manifest are also published under the checkout's existing qualification paths.

The package driver removes the input copy, unpacked work tree and private per-build cache after the final consumer exits. If a builder disappears, the next package build reconciles marked directories under the output root. A locked build or a directory referenced by a running container retains its files. The shared per-channel image cache follows the ordinary build retention policy.

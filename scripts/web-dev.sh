#!/usr/bin/env bash
# Foreground, disposable checkout web loop. Ctrl-C (or driver exit) tears it down.
set -Eeuo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$root"
. "$root/scripts/build-storage.sh"
. "$root/scripts/project-tmp.sh"
case ${1:-} in
  run) shift ;;
  *) echo "Usage: bash scripts/web-dev.sh run [--seed [--native-no-engine]] [-- DRIVER [ARG ...]]
       bash scripts/web-dev.sh run --live --approval-ref REF [--project ABS_GIT_REPO | --luna-only] [-- DRIVER [ARG ...]]" >&2; exit 2 ;;
esac
seed=0 live=0 approval_ref= live_project=
live_selection=()
real_home=$HOME
while (($#)); do
  case $1 in
    --seed) seed=1; shift ;;
    --live) live=1; shift ;;
    --luna-only) live_selection=(--luna-only); shift ;;
    --approval-ref) (($# >= 2)) || { echo '--approval-ref needs a value' >&2; exit 2; }; approval_ref=$2; shift 2 ;;
    --project) (($# >= 2)) || { echo '--project needs a value' >&2; exit 2; }; live_project=$2; shift 2 ;;
    *) break ;;
  esac
done
if ((${#live_selection[@]})) && [[ $live != 1 || -n $live_project ]]; then
  echo '--luna-only requires --live and a launcher-created disposable project' >&2
  exit 2
fi
if ((live)); then
  ((!seed)) || { echo '--live cannot be combined with --seed' >&2; exit 2; }
  [[ -n $approval_ref && $approval_ref =~ ^[A-Za-z0-9._:-]{1,120}$ ]] || { echo '--live is paid: it requires --approval-ref naming the owner request (letters, digits, . _ : -)' >&2; exit 2; }
else
  [[ -z $approval_ref && -z $live_project ]] || { echo '--approval-ref and --project require --live' >&2; exit 2; }
fi
service_args=()
if [[ ${1:-} == --native-no-engine ]]; then
  ((seed)) || { echo '--native-no-engine requires --seed' >&2; exit 2; }
  service_args+=(--seeded-native-no-engine)
  shift
fi
if (($#)); then [[ $1 == -- ]] || { echo "Expected -- before driver" >&2; exit 2; }; shift; (($#)) || exit 2; fi
if ((${#service_args[@]} && !$#)); then
  echo '--native-no-engine requires a driver' >&2; exit 2
fi
live_root=
if ((live)); then
  live_root=$real_home/.cache/cortex-scratch/live-projects
  if [[ -n $live_project ]]; then
    [[ $live_project == /* && -d $live_project ]] || { echo '--project must be an existing absolute directory' >&2; exit 2; }
    live_project=$(realpath -e -- "$live_project")
    case $live_project/ in "$root"/*|/) echo '--project must be outside this checkout' >&2; exit 2 ;; esac
    case $root/ in "$live_project"/*) echo '--project must not contain this checkout' >&2; exit 2 ;; esac
    [[ ! -e $live_project/.cortex && ! -e $live_project/.cortex-dev ]] || { echo '--project looks like a registered Cortex project; use a disposable repository' >&2; exit 2; }
    [[ $(env GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$live_project" rev-parse --show-toplevel 2>/dev/null) == "$live_project" ]] || { echo '--project must be the top level of a Git repository' >&2; exit 2; }
  fi
fi
live_config_source=${XDG_CONFIG_HOME:-$real_home/.config}/cortex
# Use the same bounded shared Cargo cache as other checkout builds.
CORTEX_WORKSPACE_CHANNEL=dev CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} timeout --kill-after=5 600 \
  "$root/scripts/with-build-storage.sh" "$HOME/.cargo/bin/cargo" build --locked --offline -p workspace-service --bin workspace-service
service="${CARGO_TARGET_DIR:-$root/target}/debug/workspace-service"
[[ -x $service ]] || { echo "Service binary not found: $service" >&2; exit 1; }
if ((seed)); then
  # The seed writes format-14 history through the Core store (cortex-xtask webdev-sql).
  CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} timeout --kill-after=5 600 \
    "$root/scripts/with-build-storage.sh" "$HOME/.cargo/bin/cargo" build --locked --offline -p cortex-xtask
  export WEBDEV_XTASK="${CARGO_TARGET_DIR:-$root/target}/debug/cortex-xtask"
  [[ -x $WEBDEV_XTASK ]] || { echo "cortex-xtask binary not found: $WEBDEV_XTASK" >&2; exit 1; }
fi
# The disposable service roots must lie outside every checkout (the owner-root guards refuse
# storage under a project) and keep the service socket path short: a `wd.` directory in the
# caller's TMPDIR when that is outside Git, else in the user's cache. Never the system /tmp.
scratch=$(outside_git_scratch wd)
chmod 700 "$scratch"
. "$root/scripts/owned-test-process.sh"
service_slot=service-initial
service_pid= web_pid=
cleanup() {
  local rc=$?
  trap - EXIT HUP INT TERM
  stop_owned_test web || :
  stop_owned_test "$service_slot" || :
  rm -rf --one-file-system -- "$scratch"
  [[ -z ${live_project_owned:-} || $live_project_owned != "$real_home"/.cache/cortex-scratch/live-projects/run.* ]] || rm -rf --one-file-system -- "$live_project_owned"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
cc -std=c11 -O2 -Wall -Wextra -Werror "$root/scripts/owned-test-process.c" -o "$scratch/owned-test-process"
mkdir -m 700 "$scratch"/{home,run,config,state,cache,data,projects}
live_env=() live_project_owned=
project_root=$scratch/projects/example
allowed_root=$scratch/projects
gitq() { env HOME="$scratch/home" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git "$@"; }
if ((live)); then
  printf '%s\n' "$approval_ref" >"$scratch/live-approval-ref"
  # Disposable project: the given one, or a fresh repository outside this checkout (removed on exit).
  if [[ -z $live_project ]]; then
    mkdir -p -m 700 -- "$live_root"
    live_project=$(mktemp -d "$live_root/run.XXXXXX")
    live_project_owned=$live_project
    gitq -C "$live_project" init -q --template=
    printf '# Disposable live-test project\n' >"$live_project/README.md"
    gitq -C "$live_project" add README.md
    gitq -C "$live_project" -c user.name=webdev -c user.email=webdev@localhost -c commit.gpgsign=false commit -q --no-verify -m 'Initial commit'
  fi
  project_root=$(realpath -e -- "$live_project")
  # Release settings are read-only inputs; the private Dev config root gets a sanitized copy.
  [[ -d $live_config_source ]] || { echo "Release machine settings not found at $live_config_source" >&2; exit 1; }
  mkdir -p -m 700 "$scratch/config/cortex-workspace-dev/cortex"
  node "$root/scripts/web-dev-live-settings.mjs" "$live_config_source" "$scratch/config/cortex-workspace-dev/cortex" "${live_selection[@]}" | tee "$scratch/live-settings.txt"
  # Native login status by exit code only; no credential is read or printed.
  login_status() { local rc=0; if command -v "$2" >/dev/null 2>&1; then timeout --kill-after=2 8 "${@:2}" </dev/null >/dev/null 2>&1 || rc=$?; printf '%s exit=%s\n' "$1" "$rc"; else printf '%s not-installed\n' "$1"; fi; }
  { login_status codex codex login status; login_status claude claude auth status; login_status gh gh auth status --active --hostname github.com
    if command -v opencode >/dev/null 2>&1 || [[ -x $real_home/.opencode/bin/opencode ]]; then echo 'opencode installed (login not probed: its listing prints account names)'; else echo 'opencode not-installed'; fi
  } | tee "$scratch/live-login-status.txt"
  if ((${#live_selection[@]})); then
    grep -Fxq 'codex exit=0' "$scratch/live-login-status.txt" || { echo 'Codex login required' >&2; exit 1; }
    live_env+=(WEBDEV_LUNA_ONLY=1)
  fi
  live_env+=(GH_CONFIG_DIR="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$real_home/.config}/gh}" DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/bus}")
  [[ -z ${CODEX_HOME:-} ]] || live_env+=(CODEX_HOME="$CODEX_HOME")
  [[ -z ${CLAUDE_CONFIG_DIR:-} ]] || live_env+=(CLAUDE_CONFIG_DIR="$CLAUDE_CONFIG_DIR")
  live_home=$real_home
  live_env+=(WEBDEV_LIVE=1 WEBDEV_PROJECT_ROOT="$project_root")
  # The service admits projects only below its one allowed root: the live project itself, wherever it lives.
  allowed_root=$project_root
else
  mkdir "$scratch/projects/example"
  gitq -C "$scratch/projects/example" init -q --template=
  live_home=$scratch/home
fi
export HOME="$live_home" XDG_RUNTIME_DIR="$scratch/run" XDG_CONFIG_HOME="$scratch/config" XDG_STATE_HOME="$scratch/state" XDG_CACHE_HOME="$scratch/cache" XDG_DATA_HOME="$scratch/data"
export WEBDEV_SCRATCH="$scratch" WEBDEV_SOCKET="$scratch/run/cortex-workspace-dev/service.sock" TMPDIR="$scratch"
unset CORTEX_ROUTING CORTEX_WORKSPACE_DEV_EXTRACTED_PREFIX DBUS_SESSION_BUS_ADDRESS
start_service() {
  # Only the offline fixture writer needs a legacy registration. The final
  # service activates the seeded data with the normal migration path.
  local fixture=()
  if ((seed)) && [[ $service_slot == service-initial || ( $service_slot == service-seeded && ${WEBDEV_SEED_PROFILE:-default} == slice ) ]]; then
    fixture+=(CORTEX_WEBDEV_FORMAT12_FIXTURE="$scratch/projects/example")
  fi
  start_owned_test "$service_slot" "$scratch/service.out" "$scratch/service.err" env -i HOME="$HOME" PATH="$PATH" TMPDIR="$TMPDIR" LANG="${LANG:-C.UTF-8}" XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" XDG_CONFIG_HOME="$XDG_CONFIG_HOME" XDG_STATE_HOME="$XDG_STATE_HOME" XDG_CACHE_HOME="$XDG_CACHE_HOME" XDG_DATA_HOME="$XDG_DATA_HOME" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" "${live_env[@]}" "${fixture[@]}" "$service" "$allowed_root" "$root" "${service_args[@]}"
  service_pid=${owned_test_pid[$service_slot]}
  for ((i=0;i<600;i++)); do
    [[ -S $WEBDEV_SOCKET ]] && break
    kill -0 "$service_pid" 2>/dev/null || { echo 'Service exited during startup' >&2; cat "$scratch/service.err" >&2; exit 1; }
    sleep .1
  done
  [[ -S $WEBDEV_SOCKET ]] || { echo 'Service socket did not become ready' >&2; exit 1; }
}
start_service
if ((${#live_selection[@]})); then
  # 60 s initial read, 65 s catalogue deadline, 30 s final in-flight read.
  timeout --kill-after=5 165 node "$root/scripts/qualify-dev-readiness.mjs" "$WEBDEV_SOCKET" codex-acp gpt-6-luna high --web-luna-only 2>&1 | tee "$scratch/live-route.txt"
fi
if ((seed)); then
  node "$root/scripts/web-dev-seed.mjs" register
  stop_owned_test "$service_slot"
  service_slot=service-seeded
  service_pid=
  rm -f -- "$WEBDEV_SOCKET"
  node "$root/scripts/web-dev-seed.mjs" store
  start_service
  if [[ ${WEBDEV_SEED_PROFILE:-default} == slice ]]; then
    node "$root/scripts/web-dev-seed.mjs" observe
    stop_owned_test "$service_slot"
    service_slot=service-final
    service_pid=
    rm -f -- "$WEBDEV_SOCKET"
    node "$root/scripts/web-dev-seed.mjs" finalize
    start_service
  fi
fi
if ((${#service_args[@]})); then
  echo "Private run: $scratch"
  env -i HOME="$HOME" PATH="$PATH" TMPDIR="$TMPDIR" WEBDEV_SCRATCH="$WEBDEV_SCRATCH" WEBDEV_SOCKET="$WEBDEV_SOCKET" \
    XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" XDG_CONFIG_HOME="$XDG_CONFIG_HOME" XDG_STATE_HOME="$XDG_STATE_HOME" \
    XDG_CACHE_HOME="$XDG_CACHE_HOME" XDG_DATA_HOME="$XDG_DATA_HOME" "$@"
  exit
fi
start_owned_test web "$scratch/web.out" "$scratch/web.err" env -i HOME="$HOME" PATH="$PATH" TMPDIR="$TMPDIR" WEBDEV_SCRATCH="$WEBDEV_SCRATCH" WEBDEV_SOCKET="$WEBDEV_SOCKET" "${live_env[@]}" node "$root/scripts/web-dev-server.mjs"
web_pid=${owned_test_pid[web]}
report_web_startup_error() {
  local phase=$1 child=$2 log=$3 stderr=empty
  [[ ! -s $log ]] || stderr=present
  echo "web_startup_failure phase=$phase child=$child stderr=$stderr url=absent" >&2
}
for ((i=0;i<1200;i++)); do
  [[ -s $scratch/url ]] && break
  kill -0 "$web_pid" 2>/dev/null || { report_web_startup_error server_exited_before_private_url exited "$scratch/web.err"; exit 1; }
  (( i != 300 )) || echo 'web_startup_progress phase=waiting_for_private_url elapsed_seconds=30 child=alive' >&2
  sleep .1
done
[[ -s $scratch/url ]] || { report_web_startup_error private_url_deadline alive "$scratch/web.err"; exit 1; }
echo "Private run: $scratch"
echo "Open the URL stored in $scratch/url; the fragment is a private capability. Stop with Ctrl-C."
if (($#)); then env -i HOME="$HOME" PATH="$PATH" TMPDIR="$TMPDIR" WEBDEV_SCRATCH="$WEBDEV_SCRATCH" WEBDEV_SOCKET="$WEBDEV_SOCKET" "${live_env[@]}" "$@"; else wait "$web_pid"; fi

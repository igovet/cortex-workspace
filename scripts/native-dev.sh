#!/usr/bin/env bash
# Disposable seeded native development session.
set -euo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$root"
. "$root/scripts/project-tmp.sh"

if [[ ${1:-} == --driver ]]; then
  shift
  backend=$1 display=$2 auth=$3 wayland=$4 runtime=$5 binary=$6; shift 6
  export DISPLAY="$display" XAUTHORITY="$auth" WAYLAND_DISPLAY="$wayland"
  # A real Wayland session needs its compositor socket; Xvfb uses private runtime data.
  if [[ $backend == wayland ]]; then export XDG_RUNTIME_DIR="$runtime"; fi
  [[ -n $auth ]] || unset XAUTHORITY
  export SLINT_BACKEND=winit WINIT_UNIX_BACKEND="$backend"
  if [[ $backend == x11 ]]; then unset WAYLAND_DISPLAY; else unset DISPLAY; fi
  if [[ ${1:-} == --capture-driver ]]; then
    shift
    printf 'Private native display: %s (%s)\n' "$DISPLAY" "$XAUTHORITY"
    exec bash "$root/scripts/native-service-capture.sh" --driver "$binary" "$@"
  fi
  exec "$binary" --service-socket "$WEBDEV_SOCKET" --data-dir "$WEBDEV_SCRATCH/client" "$@"
fi

backend= display=${DISPLAY:-} auth=${XAUTHORITY:-} wayland=${WAYLAND_DISPLAY:-} runtime=${XDG_RUNTIME_DIR:-} xvfb=0
while (($#)); do
  case $1 in
    --xvfb) xvfb=1; backend=x11; shift ;;
    --backend) backend=${2:?Expected x11 or wayland}; shift 2 ;;
    --) shift; break ;;
    *) echo 'Usage: bash scripts/native-dev.sh [--xvfb] [--backend x11|wayland] [-- APP_ARGS...]' >&2; exit 2 ;;
  esac
done
case $backend in ''|x11|wayland) ;; *) echo 'Invalid backend' >&2; exit 2 ;; esac
if [[ ${1:-} == --capture-driver ]] && ((!xvfb)); then
  echo 'Native service capture requires --xvfb' >&2
  exit 2
fi
if ((xvfb)) && [[ $backend != x11 ]]; then echo '--xvfb requires x11' >&2; exit 2; fi
# Select the available display when no backend is specified.
if [[ -z $backend ]]; then
  if [[ -n $wayland ]]; then backend=wayland; else backend=x11; fi
fi
scratch=$(project_scratch "$root" native-dev)
xpid=
cleanup() {
  local rc=$?
  trap - EXIT HUP INT TERM
  if [[ -n $xpid ]]; then kill "$xpid" 2>/dev/null || :; wait "$xpid" 2>/dev/null || :; fi
  rm -rf --one-file-system -- "$scratch"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
if ((xvfb)); then
  command -v Xvfb >/dev/null
  command -v xauth >/dev/null
  command -v mcookie >/dev/null
  screen=1280x800x24
  [[ ${1:-} != --capture-driver ]] || screen=1920x1080x24
  auth="$scratch/Xauthority"
  touch "$auth"
  Xvfb -displayfd 3 -screen 0 "$screen" -nolisten tcp -auth "$auth" 3>"$scratch/display" >"$scratch/xvfb.log" 2>&1 &
  xpid=$!
  for ((i=0;i<100;i++)); do
    [[ -s $scratch/display ]] && break
    kill -0 "$xpid" 2>/dev/null || { cat "$scratch/xvfb.log" >&2; exit 1; }
    sleep .1
  done
  [[ -s $scratch/display ]] || { echo 'Xvfb did not become ready' >&2; exit 1; }
  display=":$(cat "$scratch/display")"
  xauth -f "$auth" add "$display" . "$(mcookie)"
  touch "$scratch/no-authority"
  if XAUTHORITY="$scratch/no-authority" xdpyinfo -display "$display" >/dev/null 2>&1; then
    echo "Xvfb accepted an unauthenticated connection" >&2; exit 1
  fi
  XAUTHORITY="$auth" xdpyinfo -display "$display" >/dev/null
fi
. "$root/scripts/build-storage.sh"
binary="${CARGO_TARGET_DIR:-$root/target}/debug/cortex-workspace-slint-desktop"
CORTEX_WORKSPACE_CHANNEL=dev timeout --kill-after=5 900 "$root/scripts/with-build-storage.sh" "$HOME/.cargo/bin/cargo" build --locked --offline -p cortex-workspace-slint-desktop
# The web loop owns the disposable service, project, fixture and teardown.
exec_cmd=(bash "$root/scripts/web-dev.sh" run --seed --native-no-engine -- bash "$root/scripts/native-dev.sh" --driver "$backend" "$display" "$auth" "$wayland" "$runtime" "$binary" "$@")
"${exec_cmd[@]}"

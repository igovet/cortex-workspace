#!/usr/bin/env bash
# No-paid shell snapshots and geometry checks. Usage:
#   bash scripts/native-screen-check.sh TASK_KEY
#   bash scripts/native-screen-check.sh --verify TASK_KEY
# A fresh key writes .design-evidence/TASK_KEY (override its parent with
# NATIVE_SCREEN_CHECK_EVIDENCE_ROOT). --verify checks existing evidence without Xvfb.
set -euo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$root"
. "$root/scripts/project-tmp.sh"

mode=--run
if [[ ${1:-} == --verify ]]; then mode=$1; shift; fi
if [[ $# != 1 || ! $1 =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$ ]]; then
    echo 'Usage: bash scripts/native-screen-check.sh [--verify] TASK_KEY' >&2
    exit 2
fi
key=$1
parent=${NATIVE_SCREEN_CHECK_EVIDENCE_ROOT:-$root/.design-evidence}
out=$parent/$key
if [[ $mode == --run && ( -e $out || -L $out ) ]]; then
    echo "native-screen-check: evidence already exists at $out; choose a fresh key or use --verify" >&2
    exit 2
fi
if [[ $mode == --verify && ( ! -d $out || -L $out ) ]]; then
    echo "native-screen-check: no capture directory at $out" >&2
    exit 2
fi

scratch=$(project_scratch "$root" native-screen-check)
xpid=
cleanup() {
    if [[ -n $xpid ]]; then
        kill "$xpid" 2>/dev/null || :
        wait "$xpid" 2>/dev/null || :
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
export TMPDIR="$scratch" TMP="$scratch" TEMP="$scratch"

example=(timeout --kill-after=5 1140 "$HOME/.cargo/bin/cargo" run --locked --offline
    -p cortex-workspace-slint-desktop --example native_screen_check --)

if [[ $mode == --verify ]]; then
    "${example[@]}" --verify "$key" "$out"
    exit
fi
for tool in Xvfb xauth mcookie xdpyinfo; do
    command -v "$tool" >/dev/null || { echo "native-screen-check: missing $tool" >&2; exit 2; }
done

# Keep windowing, configuration and runtime scratch apart from the owner session.
unset DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_RUNTIME_DIR="$scratch/runtime" XDG_CONFIG_HOME="$scratch/config" \
    XDG_CACHE_HOME="$scratch/cache" XDG_DATA_HOME="$scratch/data" XDG_STATE_HOME="$scratch/state"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$scratch/no-session-bus"
export SLINT_SCALE_FACTOR=1 WINIT_UNIX_BACKEND=x11
mkdir -m 700 -- "$XDG_RUNTIME_DIR" "$scratch/captures"

# Xvfb chooses a free display; do not attach to an inherited display, even on failure.
cookie=$(mcookie)
(umask 077; touch "$scratch/server.auth" "$scratch/client.auth" "$scratch/no-authority")
printf 'add :0 MIT-MAGIC-COOKIE-1 %s\n' "$cookie" | xauth -q -f "$scratch/server.auth"
Xvfb -displayfd 3 -auth "$scratch/server.auth" -nolisten tcp -screen 0 2048x1200x24 \
    3>"$scratch/display" 2>"$scratch/xvfb.log" &
xpid=$!
for ((i=0; i<100; i++)); do
    [[ -s $scratch/display ]] && break
    kill -0 "$xpid" 2>/dev/null || break
    sleep .1
done
if ! read -r number <"$scratch/display" || [[ ! $number =~ ^[0-9]+$ ]]; then
    echo 'native-screen-check: private Xvfb did not become ready' >&2
    cat "$scratch/xvfb.log" >&2
    exit 1
fi
export DISPLAY=:$number XAUTHORITY="$scratch/client.auth"
export CORTEX_SCREEN_CHECK_DISPLAY="$DISPLAY"
printf 'add %s MIT-MAGIC-COOKIE-1 %s\n' "$DISPLAY" "$cookie" | xauth -q -f "$XAUTHORITY"
if XAUTHORITY="$scratch/no-authority" xdpyinfo >/dev/null 2>&1; then
    echo 'native-screen-check: private Xvfb accepted an unauthenticated connection' >&2
    exit 1
fi
xdpyinfo >/dev/null
echo "native-screen-check: private Xvfb $DISPLAY accepted its cookie and rejected unauthenticated access"

"${example[@]}" --run "$key" "$scratch/captures"
# Publish only the validated set, never overwrite another run.
mkdir -p -- "$parent"
mv -T -n -- "$scratch/captures" "$out"
if [[ -d $scratch/captures ]]; then
    echo "native-screen-check: evidence appeared at $out during the run" >&2
    exit 1
fi
# --run already checked the capture manifest. The explicit --verify route
# also requires the review artifacts for s05, which are added afterwards.

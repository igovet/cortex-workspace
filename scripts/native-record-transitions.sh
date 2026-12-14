#!/usr/bin/env bash
# Record seeded transition demonstrations on a private X11 display.
# Usage: bash scripts/native-record-transitions.sh TASK_KEY
set -euo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$root"
. "$root/scripts/project-tmp.sh"

if [[ $# != 1 || ! $1 =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$ ]]; then
    echo 'Usage: bash scripts/native-record-transitions.sh TASK_KEY' >&2
    exit 2
fi
parent=${NATIVE_SCREEN_CHECK_EVIDENCE_ROOT:-$root/.design-evidence}
out=$parent/$1/recordings
[[ -d $parent/$1 && ! -L $parent/$1 && -f $parent/$1/manifest.json ]]
[[ ! -e $out && ! -L $out ]] || { echo "recordings already exist at $out" >&2; exit 2; }
for tool in Xvfb xauth mcookie xdpyinfo xdotool ffmpeg ffprobe jq sha256sum; do
    command -v "$tool" >/dev/null || { echo "native-record-transitions: missing $tool" >&2; exit 2; }
done

scratch=$(project_scratch "$root" native-record-transitions)
xpid=
app=
cleanup() {
    if [[ -n $app ]]; then
        kill "$app" 2>/dev/null || :
        wait "$app" 2>/dev/null || :
    fi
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
mkdir -- "$scratch/recordings"
capture_hash=$(sha256sum <"$parent/$1/manifest.json")
timeout --kill-after=5 1140 "$HOME/.cargo/bin/cargo" build --locked --offline \
    -p cortex-workspace-slint-desktop --example native_screen_check --example native_board_crossing \
    --message-format=json-render-diagnostics >"$scratch/build.jsonl"
example() {
    jq -er --arg name "$1" 'select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable' "$scratch/build.jsonl"
}
screen=$(example native_screen_check)
board=$(example native_board_crossing)
# Keep windowing, configuration and runtime scratch apart from the owner session.
unset DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_RUNTIME_DIR="$scratch/runtime" XDG_CONFIG_HOME="$scratch/config" \
    XDG_CACHE_HOME="$scratch/cache" XDG_DATA_HOME="$scratch/data" XDG_STATE_HOME="$scratch/state"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$scratch/no-session-bus"
export SLINT_SCALE_FACTOR=1 WINIT_UNIX_BACKEND=x11 SLINT_BACKEND=winit-software
mkdir -m 700 -- "$XDG_RUNTIME_DIR"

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
    echo 'native-record-transitions: private Xvfb did not become ready' >&2
    cat "$scratch/xvfb.log" >&2
    exit 1
fi
export DISPLAY=:$number XAUTHORITY="$scratch/client.auth"
export CORTEX_SCREEN_CHECK_DISPLAY="$DISPLAY"
printf 'add %s MIT-MAGIC-COOKIE-1 %s\n' "$DISPLAY" "$cookie" | xauth -q -f "$XAUTHORITY"
if XAUTHORITY="$scratch/no-authority" xdpyinfo >/dev/null 2>&1; then
    echo 'native-record-transitions: private Xvfb accepted an unauthenticated connection' >&2
    exit 1
fi
xdpyinfo >/dev/null
echo "native-record-transitions: private Xvfb $DISPLAY accepted its cookie and rejected unauthenticated access"

record() {
    local name=$1 win=
    shift
    "$@" &
    app=$!
    for ((i=0; i<100; i++)); do
        win=$(xdotool search --onlyvisible --pid "$app" 2>/dev/null || :)
        [[ $win =~ ^[0-9]+$ ]] && break
        kill -0 "$app" 2>/dev/null || break
        sleep .05
    done
    [[ $win =~ ^[0-9]+$ ]] || { echo "no visible X11 window for $name" >&2; exit 1; }
    ffmpeg -nostdin -hide_banner -loglevel error -f x11grab -framerate 30 -draw_mouse 0 \
        -window_id "$win" -i "$DISPLAY" -t 5 -c:v libx264 -preset ultrafast -pix_fmt yuv420p \
        -movflags +faststart "$scratch/recordings/$name.mp4"
    wait "$app"
    app=
    ffprobe -v error -select_streams v:0 -show_entries stream=codec_name,width,height,nb_frames \
        -of csv=p=0 "$scratch/recordings/$name.mp4"
    ffmpeg -nostdin -v error -xerror -i "$scratch/recordings/$name.mp4" -map 0:v:0 -f null -
}

record board-crossing "$board" --period-ms 2000 --quit-after-ms 6500
for clip in work-panel-sheet page-switch feed-insert phone-stack; do
    record "$clip" "$screen" --record "$clip"
done
[[ $(sha256sum <"$parent/$1/manifest.json") == "$capture_hash" ]] || {
    echo 'native-record-transitions: capture manifest changed during recording' >&2
    exit 1
}
(
    cd -- "$scratch/recordings"
    printf '%s  ../manifest.json\n' "${capture_hash%% *}"
    sha256sum -- board-crossing.mp4 work-panel-sheet.mp4 page-switch.mp4 feed-insert.mp4 phone-stack.mp4
) >"$scratch/recordings/SHA256SUMS"
mv -T -n -- "$scratch/recordings" "$out"
[[ ! -d $scratch/recordings ]] || { echo "recordings appeared at $out during the run" >&2; exit 1; }

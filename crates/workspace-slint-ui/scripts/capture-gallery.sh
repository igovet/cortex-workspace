#!/usr/bin/env bash
# Capture the native kit gallery on a private, authenticated Xvfb (never the
# owner's display) with Slint's winit backend and software renderer.
#
#   crates/workspace-slint-ui/scripts/capture-gallery.sh [OUT_DIR]
#
# OUT_DIR defaults to .design-evidence/s03 in the checkout. Writes
# gallery/<page>-<theme>@<scale>x.png and concepts/*.png. Optional
# GALLERY_PAGES (none to skip) / GALLERY_SCALES / GALLERY_CONCEPTS (0 to skip,
# panels or phone for one concept) narrow a run.
# Scratch lives in the project's .tmp and is removed on exit.
set -euo pipefail
umask 022

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(cd -- "$here/../../.." && pwd)
out=${1:-$root/.design-evidence/s03}
cargo=${CARGO:-$HOME/.cargo/bin/cargo}
pages=${GALLERY_PAGES:-tokens type type-150 controls surfaces overlays copy copy-edge dialog sheet content touch motion}
scales=${GALLERY_SCALES:-1 2}
concepts=${GALLERY_CONCEPTS:-1}
[[ $pages == none ]] && pages=

for tool in Xvfb xauth mcookie xdpyinfo timeout; do
    command -v "$tool" >/dev/null || { echo "capture-gallery: missing $tool" >&2; exit 2; }
done

# shellcheck source=../../../scripts/project-tmp.sh
. "$root/scripts/project-tmp.sh"
scratch=$(project_scratch "$root" gallery-capture)
xvfb_pid=
cleanup() {
    if [[ -n $xvfb_pid ]]; then
        kill "$xvfb_pid" 2>/dev/null || :
        wait "$xvfb_pid" 2>/dev/null || :
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT INT TERM

echo "capture-gallery: building the gallery example"
timeout --kill-after=5 1140 "$cargo" build --locked --offline -p workspace-slint-ui \
    --features spike --example gallery
bin=$root/target/debug/examples/gallery
[[ -x $bin ]] || { echo "capture-gallery: missing $bin" >&2; exit 1; }

# Private display: Xvfb chooses a free number (-displayfd) and admits only our cookie.
cookie=$(mcookie)
: >"$scratch/server.auth"
: >"$scratch/client.auth"
printf 'add :0 MIT-MAGIC-COOKIE-1 %s\n' "$cookie" | xauth -q -f "$scratch/server.auth"
Xvfb -displayfd 3 -auth "$scratch/server.auth" -nolisten tcp -screen 0 3000x2400x24 \
    3>"$scratch/display" 2>"$scratch/xvfb.log" &
xvfb_pid=$!
for _ in $(seq 100); do
    [[ -s $scratch/display ]] && break
    sleep 0.1
done
read -r number <"$scratch/display" || { echo "capture-gallery: Xvfb gave no display" >&2; exit 1; }
export DISPLAY=:$number
export XAUTHORITY=$scratch/client.auth
printf 'add %s MIT-MAGIC-COOKIE-1 %s\n' "$DISPLAY" "$cookie" | xauth -q -f "$XAUTHORITY"
xdpyinfo >/dev/null || { echo "capture-gallery: private display refused its client" >&2; exit 1; }
unset WAYLAND_DISPLAY WAYLAND_SOCKET
export SLINT_BACKEND=winit-software
export XDG_RUNTIME_DIR=$scratch/run
mkdir -m 700 -p "$XDG_RUNTIME_DIR"

stamp="$(git -C "$root" rev-parse --short HEAD) + worktree"
mkdir -p "$out/gallery" "$out/concepts"

shot() { # scale out-file gallery-args...
    local scale=$1 file=$2
    shift 2
    SLINT_SCALE_FACTOR=$scale timeout --kill-after=5 60 "$bin" "$@" --stamp "$stamp" --out "$file"
}

for scale in $scales; do
    for page in $pages; do
        for theme in light dark; do
            shot "$scale" "$out/gallery/$page-$theme@${scale}x.png" --page "$page" --theme "$theme"
        done
    done
done

if [[ $concepts != 0 ]]; then
    for theme in light dark; do
        [[ $concepts == phone ]] || for width in 1280 960 720 390; do
            shot 1 "$out/concepts/panels-$width-$theme.png" --page concept-panels \
                --concept-width "$width" --theme "$theme"
        done
        [[ $concepts == panels ]] ||
            shot 1 "$out/concepts/phone-controls-$theme.png" --page concept-phone --theme "$theme"
    done
fi
# A SHA-256 manifest of every image in each directory, so the README never copies hashes.
# Leave an existing manifest untouched when that capture class was not selected
# or did not produce images.
if [[ -n $pages ]] && compgen -G "$out/gallery/*.png" >/dev/null; then
    (cd "$out/gallery" && sha256sum -- *.png >SHA256SUMS)
fi
if [[ $concepts != 0 ]] && compgen -G "$out/concepts/*.png" >/dev/null; then
    (cd "$out/concepts" && sha256sum -- *.png >SHA256SUMS)
fi
echo "capture-gallery: done ($out)"

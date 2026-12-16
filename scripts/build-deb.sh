#!/usr/bin/env bash
# Build dist/cortex-workspace_<version>_amd64.deb. Builds only inside the repo (dist/); never
# installs anything. See docs/PACKAGING.md.
set -euo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG=cortex-workspace-next
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n1)"; VERSION="${VERSION:-0.1.0}"
ARCH=amd64
DIST="$ROOT/dist"
CACHE="$ROOT/.cache/engines"
OFFLINE=0
BINARY=""
SKIP_BUILD=0
MAINTAINER=""

usage() {
    cat <<USAGE
Usage: scripts/build-deb.sh [options]
  --binary <path>        use this executable instead of target/release/cortex-desktop
  --skip-build           do not run cargo build (use existing target/release/cortex-desktop)
  --offline              never download: use only .cache/engines (incl. its npm cache)
  --version <v>          package version (default: $VERSION)
  --maintainer <str>     "Name <mail>" (default: git config, else Cortex <igovet@gmail.com>)
  -h, --help
Output: dist/${PKG}_<version>_${ARCH}.deb
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --binary) BINARY="${2:?--binary needs a path}"; SKIP_BUILD=1; shift 2;;
        --skip-build) SKIP_BUILD=1; shift;;
        --offline) OFFLINE=1; shift;;
        --version) VERSION="${2:?}"; shift 2;;
        --maintainer) MAINTAINER="${2:?}"; shift 2;;
        -h|--help) usage; exit 0;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2;;
    esac
done

die() { echo "error: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "required tool missing: $1"; }
log() { echo "==> $*"; }

need curl; need sha256sum; need tar; need xz; need dpkg-deb; need dpkg-query; need install; need cp; need sed; need awk; need du
[ "$SKIP_BUILD" = 1 ] && [ -z "$BINARY" ] || true
if [ "$SKIP_BUILD" = 0 ]; then need cargo; fi

# --- maintainer ---
if [ -z "$MAINTAINER" ]; then
    gn="$(git -C "$ROOT" config user.name 2>/dev/null || true)"
    ge="$(git -C "$ROOT" config user.email 2>/dev/null || true)"
    if [ -n "$gn" ] && [ -n "$ge" ]; then MAINTAINER="$gn <$ge>"; else MAINTAINER="Cortex <igovet@gmail.com>"; fi
fi

# --- binary ---
if [ -z "$BINARY" ]; then
    if [ "$SKIP_BUILD" = 0 ]; then
        log "cargo build --release -p cortex-desktop"
        (cd "$ROOT" && cargo build --release -p cortex-desktop)
    fi
    BINARY="$ROOT/target/release/cortex-desktop"
fi
[ -f "$BINARY" ] && [ -x "$BINARY" ] || die "binary not found or not executable: $BINARY"
[ -d "$ROOT/resources" ] || die "missing $ROOT/resources"

STAGE="$DIST/stage"
case "$STAGE" in "$ROOT"/dist/*) ;; *) die "refusing unsafe stage path $STAGE";; esac
rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" "$STAGE/usr/bin" "$STAGE/usr/lib/$PKG" "$STAGE/usr/share/applications" "$STAGE/usr/share/doc/$PKG"

# --- application ---
log "binary: $BINARY"
install -m 755 "$BINARY" "$STAGE/usr/bin/$PKG"
if command -v strip >/dev/null 2>&1; then strip --strip-unneeded "$STAGE/usr/bin/$PKG" 2>/dev/null || true; fi

log "resources"
cp -a "$ROOT/resources" "$STAGE/usr/lib/$PKG/resources"

# --- desktop entry + icons ---
install -m 644 "$ROOT/packaging/cortex-workspace-next.desktop" "$STAGE/usr/share/applications/$PKG.desktop"
for s in 32 48 64 128 256 512; do
    src="$ROOT/packaging/icons/cortex-$s.png"
    [ -f "$src" ] || die "missing icon $src"
    install -D -m 644 "$src" "$STAGE/usr/share/icons/hicolor/${s}x${s}/apps/$PKG.png"
done

# --- engines: all pinned in packaging/engines/, fetched from official upstreams, checksum-verified ---
jget() { sed -n "s/.*\"$2\": *\"\([^\"]*\)\".*/\1/p" "$1" | head -n1; }
fetch() { # fetch <url> <sha256> <dest>
    local url="$1" sha="$2" dest="$3"
    if [ -f "$dest" ] && [ "$(sha256sum "$dest" | cut -d' ' -f1)" = "$sha" ]; then log "cached $(basename "$dest")"; return; fi
    [ "$OFFLINE" = 0 ] || die "offline: $(basename "$dest") missing or checksum mismatch in $CACHE"
    log "download $url"
    mkdir -p "$CACHE"
    curl -fsSL --retry 3 -o "$dest.part" "$url"
    [ "$(sha256sum "$dest.part" | cut -d' ' -f1)" = "$sha" ] || { rm -f "$dest.part"; die "sha256 mismatch for $url"; }
    mv "$dest.part" "$dest"
}
EP="$ROOT/packaging/engines"
for f in package.json package-lock.json node.json opencode.json; do [ -f "$EP/$f" ] || die "missing $EP/$f"; done
NODE_VER="$(jget "$EP/node.json" version)"; NODE_URL="$(jget "$EP/node.json" url)"; NODE_SHA="$(jget "$EP/node.json" sha256)"
OC_VER="$(jget "$EP/opencode.json" version)"; OC_URL="$(jget "$EP/opencode.json" url)"; OC_SHA="$(jget "$EP/opencode.json" sha256)"
OC_OUT="$(jget "$EP/opencode.json" version_output)"
[ -n "$NODE_VER" ] && [ -n "$NODE_URL" ] && [ -n "$NODE_SHA" ] && [ -n "$OC_URL" ] && [ -n "$OC_SHA" ] || die "incomplete node.json/opencode.json"

mkdir -p "$CACHE"
NODE_TAR="$CACHE/$(basename "$NODE_URL")"; OC_TAR="$CACHE/$(basename "$OC_URL")"
fetch "$NODE_URL" "$NODE_SHA" "$NODE_TAR"
fetch "$OC_URL" "$OC_SHA" "$OC_TAR"
NODE_X="$CACHE/node-$NODE_VER-$NODE_SHA"
if [ ! -x "$NODE_X/bin/node" ]; then
    rm -rf "$NODE_X.tmp"; mkdir -p "$NODE_X.tmp"
    tar -xJf "$NODE_TAR" -C "$NODE_X.tmp" --strip-components=1
    mv "$NODE_X.tmp" "$NODE_X"
fi
[ "$("$NODE_X/bin/node" --version)" = "v$NODE_VER" ] || die "node version mismatch (want v$NODE_VER)"

E="$STAGE/usr/lib/$PKG/engines"
mkdir -p "$E/node/bin" "$E/opencode/bin"
install -m 755 "$NODE_X/bin/node" "$E/node/bin/node"
install -m 644 "$NODE_X/LICENSE" "$E/node/LICENSE"
install -m 644 "$EP/package.json" "$E/package.json"
install -m 644 "$EP/package-lock.json" "$E/package-lock.json"
log "npm ci (node v$NODE_VER, npm cache $CACHE/npm)"
NPM_FLAGS=(--omit=dev --ignore-scripts=false --no-audit --no-fund --cache "$CACHE/npm")
[ "$OFFLINE" = 0 ] || NPM_FLAGS+=(--offline)
(cd "$E" && PATH="$NODE_X/bin:$PATH" "$NODE_X/bin/node" "$NODE_X/lib/node_modules/npm/bin/npm-cli.js" ci "${NPM_FLAGS[@]}")
rm -f "$E/node_modules/.package-lock.json"

# opencode: official GitHub release tarball (not published on npm at this version)
OC_X="$CACHE/opencode-$OC_VER-$OC_SHA"
if [ ! -x "$OC_X/opencode" ]; then
    rm -rf "$OC_X.tmp"; mkdir -p "$OC_X.tmp"; tar -xzf "$OC_TAR" -C "$OC_X.tmp"
    [ -f "$OC_X.tmp/opencode" ] || die "opencode tarball has no 'opencode' binary"
    mv "$OC_X.tmp" "$OC_X"
fi
install -m 755 "$OC_X/opencode" "$E/opencode/bin/opencode"

# --- verification ---
for f in claude-agent-acp codex-acp; do
    [ -f "$E/node_modules/@agentclientprotocol/$f/dist/index.js" ] || die "engine entry missing: $f/dist/index.js"
done
"$E/node/bin/node" --check "$E/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js" || die "node --check failed"
[ "$("$E/opencode/bin/opencode" --version 2>/dev/null | head -n1)" = "$OC_OUT" ] || die "staged opencode --version != '$OC_OUT'"
acp_check() { # acp_check <name> <cmd...>: must answer ACP initialize
    local name="$1"; shift
    local out
    out="$( (printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}'; sleep 6) \
        | timeout 20 "$@" 2>/dev/null | head -c 2000 || true)"
    case "$out" in *'"id":1'*'"result"'*) log "$name answered ACP initialize";; *) die "$name did not answer ACP initialize";; esac
}
acp_check claude-agent-acp "$E/node/bin/node" "$E/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js"
acp_check codex-acp "$E/node/bin/node" "$E/node_modules/@agentclientprotocol/codex-acp/dist/index.js"
acp_check opencode "$E/opencode/bin/opencode" acp
log "engines: $(du -sh "$E" | cut -f1)"

# --- engines manifest (default launch commands) ---
cat > "$E/engines.json" <<MAN
{
  "claude-agent-acp": ["/usr/lib/$PKG/engines/node/bin/node", "/usr/lib/$PKG/engines/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js"],
  "codex-acp": ["/usr/lib/$PKG/engines/node/bin/node", "/usr/lib/$PKG/engines/node_modules/@agentclientprotocol/codex-acp/dist/index.js"],
  "opencode": ["/usr/lib/$PKG/engines/opencode/bin/opencode", "acp"]
}
MAN
chmod 644 "$E/engines.json"

# --- docs ---
cat > "$STAGE/usr/share/doc/$PKG/copyright" <<COPY
Cortex Workspace is proprietary software of its author.
Bundled components under /usr/lib/$PKG/engines (Node.js runtime, OpenCode, npm packages) keep their own
licenses, shipped alongside them (see LICENSE files in each directory).
COPY
chmod 644 "$STAGE/usr/share/doc/$PKG/copyright"

# --- permissions ---
chmod -R u+rwX,go+rX,go-w "$STAGE"

# --- dependencies ---
# slint (winit + femtovg) dlopens most of these at runtime, so dpkg-shlibdeps alone misses them.
STATIC_DEPS=(libc6 libfontconfig1 libfreetype6 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0
             libwayland-cursor0 libwayland-egl1 libx11-6 libxcursor1 libxi6 libxrandr2 libx11-xcb1
             libgl1 libegl1 libgcc-s1 bubblewrap)
declare -A DEPS=()
for d in "${STATIC_DEPS[@]}"; do DEPS[$d]=""; done
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    TMPD="$(mktemp -d "$DIST/shlibdeps.XXXXXX")"
    mkdir -p "$TMPD/debian"
    printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' "$PKG" "$PKG" > "$TMPD/debian/control"
    sd="$(cd "$TMPD" && dpkg-shlibdeps -O --ignore-missing-info -e"$STAGE/usr/bin/$PKG" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')" || sd=""
    rm -rf "$TMPD"
    IFS=',' read -ra parts <<<"$sd"
    for p in "${parts[@]}"; do
        p="$(echo "$p" | sed 's/^ *//;s/ *$//')"; [ -n "$p" ] || continue
        name="${p%% *}"; DEPS[$name]="${p#"$name"}"
    done
else
    log "dpkg-shlibdeps not found; using static dependency list only"
fi
DEP_LINE=""
for n in $(printf '%s\n' "${!DEPS[@]}" | sort); do DEP_LINE+="${DEP_LINE:+, }$n${DEPS[$n]}"; done

# --- control ---
SIZE_KB="$(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)"
cat > "$STAGE/DEBIAN/control" <<CTL
Package: $PKG
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Installed-Size: $SIZE_KB
Depends: $DEP_LINE
Recommends: xdg-desktop-portal
Section: devel
Priority: optional
Homepage: https://github.com/igovet
Description: Cortex Workspace — minimal desktop orchestrator
 Desktop orchestrator for AI coding agents. Ships the cortex-workspace-next
 application, its MCP tools channel (cortex-workspace-next mcp), agent resources
 and bundled ACP engine adapters (claude-agent-acp, codex-acp) with a Node.js
 runtime under /usr/lib/cortex-workspace-next/engines. Installs side by side with cortex-workspace.
CTL
for s in postinst postrm; do install -m 755 "$ROOT/packaging/debian/$s" "$STAGE/DEBIAN/$s"; done

# --- build ---
OUT="$DIST/${PKG}_${VERSION}_${ARCH}.deb"
rm -f "$OUT"
COMP=(-Zxz -z6)
if dpkg-deb --help 2>&1 | grep -q zstd; then COMP=(-Zzstd -z9); fi
log "dpkg-deb ${COMP[*]}"
dpkg-deb --root-owner-group "${COMP[@]}" --build "$STAGE" "$OUT"
rm -rf "$STAGE"
log "built $OUT ($(du -h "$OUT" | cut -f1))"

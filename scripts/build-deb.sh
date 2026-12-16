#!/usr/bin/env bash
# Build dist/cortex-workspace_<version>_amd64.deb. Builds only inside the repo (dist/); never
# installs anything. See docs/PACKAGING.md.
set -euo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG=cortex-workspace
VERSION=2.0.0
ARCH=amd64
DIST="$ROOT/dist"
ENGINES_FROM=/usr/lib/cortex-workspace/engines
BINARY=""
OPENCODE_FROM="$HOME/.opencode/bin/opencode"
OPENCODE_VERSION="opencode v2.4.5"
SKIP_BUILD=0
MAINTAINER=""

usage() {
    cat <<USAGE
Usage: scripts/build-deb.sh [options]
  --binary <path>        use this executable instead of target/release/cortex-desktop
  --skip-build           do not run cargo build (use existing target/release/cortex-desktop)
  --engines-from <dir>   engines tree to copy node/ + node_modules from
                         (default: $ENGINES_FROM, must contain node/, node_modules/, package-lock.json)
  --opencode-from <path> opencode standalone binary (default: ~/.opencode/bin/opencode;
                         `--version` must print exactly "opencode v2.4.5")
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
        --engines-from) ENGINES_FROM="${2:?--engines-from needs a dir}"; shift 2;;
        --opencode-from) OPENCODE_FROM="${2:?--opencode-from needs a path}"; shift 2;;
        --version) VERSION="${2:?}"; shift 2;;
        --maintainer) MAINTAINER="${2:?}"; shift 2;;
        -h|--help) usage; exit 0;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2;;
    esac
done

die() { echo "error: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "required tool missing: $1"; }
log() { echo "==> $*"; }

need dpkg-deb; need dpkg-query; need install; need cp; need sed; need awk; need du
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

# --- engines source ---
NODE_SRC="$ENGINES_FROM/node/bin/node"
[ -x "$NODE_SRC" ] || die "no node runtime at $NODE_SRC (use --engines-from <dir>)"
[ -d "$ENGINES_FROM/node_modules" ] || die "no node_modules in $ENGINES_FROM"
[ -f "$ENGINES_FROM/package-lock.json" ] || die "no package-lock.json in $ENGINES_FROM (needed to resolve the dependency closure)"
PINS="$ROOT/packaging/engines/package.json"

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
install -m 644 "$ROOT/packaging/cortex-workspace.desktop" "$STAGE/usr/share/applications/$PKG.desktop"
for s in 32 48 64 128 256 512; do
    src="$ROOT/packaging/icons/cortex-$s.png"
    [ -f "$src" ] || die "missing icon $src"
    install -D -m 644 "$src" "$STAGE/usr/share/icons/hicolor/${s}x${s}/apps/$PKG.png"
done

# --- engines: node runtime + only the two pinned packages and their dependency closure ---
log "engines from $ENGINES_FROM"
E="$STAGE/usr/lib/$PKG/engines"
mkdir -p "$E/node_modules"
cp -a "$ENGINES_FROM/node" "$E/node"
CLOSURE="$DIST/engines-closure.txt"
mkdir -p "$DIST"
"$NODE_SRC" - "$ENGINES_FROM/package-lock.json" "$ENGINES_FROM/node_modules" "$PINS" >"$CLOSURE" <<'JS'
const fs = require('fs'), path = require('path');
const [lockFile, nm, pinsFile] = process.argv.slice(2);
const lock = JSON.parse(fs.readFileSync(lockFile, 'utf8')).packages;
const pins = JSON.parse(fs.readFileSync(pinsFile, 'utf8')).dependencies;
const seen = new Set();
const resolve = (from, name) => {
  let base = from; // lock key of requirer ('' for root)
  for (;;) {
    const key = (base ? base + '/' : '') + 'node_modules/' + name;
    if (lock[key]) return key;
    if (!base) return null;
    const i = base.lastIndexOf('/node_modules/');
    base = i === -1 ? '' : base.slice(0, i);
  }
};
const visit = (key) => {
  if (seen.has(key)) return;
  seen.add(key);
  const p = lock[key];
  const deps = Object.assign({}, p.dependencies, p.optionalDependencies, p.peerDependencies);
  const optional = new Set(Object.keys(p.optionalDependencies || {}));
  for (const d of Object.keys(deps)) {
    const k = resolve(key, d);
    if (!k) { if (!optional.has(d) && !(p.peerDependenciesMeta||{})[d]) console.error('unresolved ' + d + ' of ' + key); continue; }
    visit(k);
  }
};
for (const [name, ver] of Object.entries(pins)) {
  const k = 'node_modules/' + name;
  if (!lock[k]) { console.error('pinned package not in lock: ' + name); process.exit(3); }
  if (lock[k].version !== ver) { console.error('version mismatch for ' + name + ': lock has ' + lock[k].version + ', pin ' + ver); process.exit(3); }
  visit(k);
}
for (const key of [...seen].sort()) {
  const dir = path.join(nm, key.replace(/^node_modules\//, ''));
  if (fs.existsSync(dir)) console.log(key);                       // installed here
  else if (!lock[key].optional) { console.error('missing required package dir: ' + dir); process.exit(4); }
  // optional + not installed (other platforms' native builds): skipped
}
JS
[ -s "$CLOSURE" ] || die "empty dependency closure"
# Copy top-level closure entries (nested node_modules come with their parent), skipping nested keys
# already inside a copied parent.
while IFS= read -r key; do
    rel="${key#node_modules/}"
    case "$rel" in */node_modules/*) continue;; esac
    mkdir -p "$E/node_modules/$(dirname "$rel")"
    cp -a "$ENGINES_FROM/node_modules/$rel" "$E/node_modules/$rel"
done < "$CLOSURE"
install -m 644 "$PINS" "$E/package.json"
install -m 644 "$ENGINES_FROM/package-lock.json" "$E/package-lock.json"
for f in claude-agent-acp codex-acp; do
    [ -f "$E/node_modules/@agentclientprotocol/$f/dist/index.js" ] || die "engine entry missing: $f/dist/index.js"
done
# Sanity: staged claude-agent-acp loads under the bundled node (module resolution check).
if ! "$E/node/bin/node" --check "$E/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js" 2>/dev/null; then
    die "staged claude-agent-acp failed node --check"
fi
log "engines: $(wc -l <"$CLOSURE") npm packages, $(du -sh "$E" | cut -f1)"
rm -f "$CLOSURE"

# --- opencode (pinned standalone binary) ---
[ -f "$OPENCODE_FROM" ] && [ -x "$OPENCODE_FROM" ] || die "opencode binary not found/executable: $OPENCODE_FROM (use --opencode-from)"
got="$("$OPENCODE_FROM" --version 2>/dev/null | head -n1)" || got=""
[ "$got" = "$OPENCODE_VERSION" ] || die "opencode version mismatch: got '$got', want '$OPENCODE_VERSION'"
mkdir -p "$E/opencode/bin"
install -m 755 "$OPENCODE_FROM" "$E/opencode/bin/opencode"
[ "$("$E/opencode/bin/opencode" --version 2>/dev/null | head -n1)" = "$OPENCODE_VERSION" ] || die "staged opencode failed --version"
# ACP smoke test: answer initialize, then kill.
oc_out="$( (printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}'; sleep 10) \
    | timeout 15 "$E/opencode/bin/opencode" acp 2>/dev/null | head -c 2000 || true)"
case "$oc_out" in *'"id":1'*'"result"'*) log "opencode acp answered initialize";; *) die "staged 'opencode acp' did not answer initialize";; esac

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
Bundled components under /usr/lib/$PKG/engines (Node.js runtime, npm packages) keep their own
licenses, shipped alongside them (see LICENSE files in each directory).
COPY
chmod 644 "$STAGE/usr/share/doc/$PKG/copyright"

# --- permissions ---
chmod -R u+rwX,go+rX,go-w "$STAGE"

# --- dependencies ---
# slint (winit + femtovg) dlopens most of these at runtime, so dpkg-shlibdeps alone misses them.
STATIC_DEPS=(libc6 libfontconfig1 libfreetype6 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0
             libwayland-cursor0 libwayland-egl1 libx11-6 libxcursor1 libxi6 libxrandr2 libx11-xcb1
             libgl1 libegl1 libgcc-s1)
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
 Desktop orchestrator for AI coding agents. Ships the cortex-workspace
 application, its MCP tools channel (cortex-workspace mcp), agent resources
 and bundled ACP engine adapters (claude-agent-acp, codex-acp) with a Node.js
 runtime under /usr/lib/cortex-workspace/engines.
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

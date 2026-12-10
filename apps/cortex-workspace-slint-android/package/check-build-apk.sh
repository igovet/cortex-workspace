#!/bin/sh
# Focused check of build-apk.sh: its success path and every failure path that must NOT publish an
# APK. The real SDK, NDK, Kotlin compiler and cargo are replaced by small stubs in a private
# scratch directory (nothing under the checkout's target/ or .workspace-build/ is touched), so the
# check proves the script's own status handling, not the Android toolchain.
#
# Usage: sh apps/cortex-workspace-slint-android/package/check-build-apk.sh   (exit 0 = all cases held)
set -u
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
for tool in zip unzip cmp sha256sum mktemp; do
    command -v "$tool" >/dev/null 2>&1 || { printf 'check-build-apk: %s not found\n' "$tool" >&2; exit 2; }
done
T=$(mktemp -d "${TMPDIR:?Set TMPDIR to private project scratch}/slint-apk-check.XXXXXX") || exit 2
trap 'rm -rf "$T"' EXIT INT TERM
failures=0
note() { printf 'check-build-apk: %s\n' "$*"; }
ok() { note "ok   - $1"; }
bad() { note "FAIL - $1"; failures=$((failures + 1)); }

# ---- stubs -------------------------------------------------------------------------------------
mkdir -p "$T/bin" "$T/home/.cargo/bin" "$T/kt" "$T/sdk/build-tools/36" "$T/sdk/platforms/android-36" \
    "$T/sdk/ndk/28/toolchains/llvm/prebuilt/linux-x86_64/bin"
: >"$T/sdk/platforms/android-36/android.jar"
printf '#!/bin/sh\nexit 0\n' >"$T/sdk/ndk/28/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"
for pattern in kotlin-compiler-embeddable kotlin-stdlib kotlin-script-runtime kotlin-reflect \
    kotlin-daemon-embeddable trove4j annotations kotlinx-coroutines-core-jvm; do
    : >"$T/kt/$pattern-1.jar"
done

cat >"$T/bin/cargo" <<'EOF'
#!/bin/sh
[ -z "${STUB_CARGO_FAIL:-}" ] || { echo 'error: could not compile' >&2; exit 101; }
td= triple=
while [ $# -gt 0 ]; do
    case "$1" in --target-dir) td=$2; shift ;; --target) triple=$2; shift ;; esac
    shift
done
[ -z "${STUB_CARGO_ALT:-}" ] || td=$STUB_CARGO_ALT
mkdir -p "$td/$triple/release"
printf 'lib-%s\n' "$triple" >"$td/$triple/release/libcortex_workspace_slint_android.so"
EOF
cat >"$T/bin/rustup" <<'EOF'
#!/bin/sh
printf 'aarch64-linux-android\nx86_64-linux-android\n'
EOF
cat >"$T/bin/java" <<'EOF'
#!/bin/sh
[ -z "${STUB_JAVA_FAIL:-}" ] || { echo 'error: unresolved reference: Foo' >&2; exit 1; }
d=
while [ $# -gt 0 ]; do [ "$1" = -d ] && d=$2; shift; done
mkdir -p "$d/dev" && printf 'class\n' >"$d/dev/Probe.class"
EOF
cat >"$T/bin/keytool" <<'EOF'
#!/bin/sh
k=
while [ $# -gt 0 ]; do [ "$1" = -keystore ] && k=$2; shift; done
printf 'keystore\n' >"$k"
EOF
cat >"$T/sdk/build-tools/36/d8" <<'EOF'
#!/bin/sh
o=
while [ $# -gt 0 ]; do [ "$1" = --output ] && o=$2; shift; done
printf 'dex\n' >"$o/classes.dex"
EOF
cat >"$T/sdk/build-tools/36/aapt2" <<'EOF'
#!/bin/sh
if [ "$1" = compile ] && [ "$2" = -o ]; then
    [ -f "$4" ] && : >"$3/drawable_ic_stat_cortex.xml.flat"
    exit $?
fi
o=
while [ $# -gt 0 ]; do [ "$1" = -o ] && o=$2; shift; done
d=$(mktemp -d) && printf 'manifest\n' >"$d/AndroidManifest.xml" && (cd "$d" && zip -q "$o" AndroidManifest.xml)
rm -rf "$d"
EOF
cat >"$T/sdk/build-tools/36/zipalign" <<'EOF'
#!/bin/sh
[ -z "${STUB_ALIGN_FAIL:-}" ] || exit 1
[ "$1" = -c ] && exit 0
prev= last=
for a do prev=$last; last=$a; done
cp "$prev" "$last"
EOF
cat >"$T/sdk/build-tools/36/apksigner" <<'EOF'
#!/bin/sh
case "$1" in
    sign)
        out= in= file_password_reads=0
        while [ $# -gt 0 ]; do
            case "$1" in
                --out) out=$2 ;;
                --ks-pass|--key-pass)
                    if [ -f "${CORTEX_ANDROID_KEYSTORE:-/dev/null}" ]; then
                        [ "$2" = "file:$CORTEX_ANDROID_KEYSTORE.password" ] || exit 1
                        file_password_reads=$((file_password_reads + 1))
                    fi ;;
            esac
            in=$1
            shift
        done
        if [ -f "${CORTEX_ANDROID_KEYSTORE:-/dev/null}" ]; then
            # The fixture has one line; the real signer consumes a line per file: argument.
            [ "$file_password_reads" = 1 ] || exit 1
        fi
        cp "$in" "$out" ;;
    verify)
        printf 'Verifies\n'
        if [ -n "${STUB_VERIFY_FAIL:-}" ]; then printf 'ERROR: DOES NOT VERIFY\n' >&2; exit 1; fi
        printf 'Verified using v2 scheme (APK Signature Scheme v2): true\n' ;;
esac
EOF
chmod +x "$T/bin/"* "$T/sdk/build-tools/36/"* "$T/sdk/ndk/28/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

OUT="$T/out"
TARGET="$T/target"
APK="$OUT/cortex-workspace-native-debug-arm64.apk"
ln -s "$T/bin/cargo" "$T/home/.cargo/bin/cargo"
ln -s "$T/bin/rustup" "$T/home/.cargo/bin/rustup"
# run_build [VAR=value ...] -- [script args]: run the real script against the stubs.
run_build() {
    _env=
    while [ "$1" != -- ]; do _env="$_env $1"; shift; done
    shift
    # shellcheck disable=SC2086
    env -u CORTEX_ANDROID_KEYSTORE -u CORTEX_ANDROID_KEYSTORE_PASSWORD \
        -u CORTEX_ANDROID_KEY_ALIAS -u CORTEX_ANDROID_DEBUG_KEYSTORE \
        $_env HOME="$T/home" PATH="$T/bin:$PATH" ANDROID_HOME="$T/sdk" NDK_HOME="$T/sdk/ndk/28" \
        BUILD_TOOLS_DIR="$T/sdk/build-tools/36" KOTLIN_LIB_DIR="$T/kt" \
        CORTEX_SLINT_ANDROID_TARGET_DIR="$TARGET" CORTEX_SLINT_ANDROID_OUT="$OUT" \
        sh "$here/build-apk.sh" "$@" >"$T/run.log" 2>&1
}
reset() { rm -rf "$OUT" "$TARGET" "$T/elsewhere"; }
expect_no_publication() {
    if [ -e "$APK" ] || [ -e "$APK.sha256" ]; then bad "$1: an APK or digest was published"; else ok "$1: nothing published"; fi
}

# 1. The success path publishes a verified archive whose digest matches and whose library is this run's.
reset
if run_build -- ; then
    [ -f "$APK" ] && (cd "$OUT" && sha256sum -c "$(basename "$APK").sha256" >/dev/null 2>&1) \
        && [ "$(unzip -p "$APK" lib/arm64-v8a/libcortex_workspace_slint_android.so)" = 'lib-aarch64-linux-android' ] \
        && ok 'success: APK, matching digest, packaged cargo library' || bad 'success: archive, digest or library wrong'
else
    bad "success path failed: $(tail -n 5 "$T/run.log")"
fi

# 2. cargo failure: nonzero, and a previously published archive does not stay behind as current.
reset
mkdir -p "$OUT" && printf 'old\n' >"$APK" && printf 'old\n' >"$APK.sha256"
if run_build STUB_CARGO_FAIL=1 -- ; then bad 'cargo failure reported success'; else ok 'cargo failure: nonzero'; fi
expect_no_publication 'cargo failure'

# 3. Cargo wrote somewhere other than the explicit target directory while a stale library sits in it.
reset
mkdir -p "$TARGET/aarch64-linux-android/release"
printf 'stale\n' >"$TARGET/aarch64-linux-android/release/libcortex_workspace_slint_android.so"
if run_build "STUB_CARGO_ALT=$T/elsewhere" -- ; then bad 'alternate target output reported success'; else ok 'alternate target output: nonzero'; fi
expect_no_publication 'alternate target output'

# 4. Kotlin compiler failure.
reset
if run_build STUB_JAVA_FAIL=1 -- ; then bad 'Kotlin failure reported success'; else ok 'Kotlin failure: nonzero'; fi
expect_no_publication 'Kotlin failure'
grep -q 'unresolved reference' "$T/run.log" && ok 'Kotlin failure: compiler output shown' || bad 'Kotlin failure: compiler output hidden'

# 5. apksigner verify prints "Verifies" but exits nonzero (the status a pipeline to sed used to hide).
reset
if run_build STUB_VERIFY_FAIL=1 -- ; then bad 'verifier failure reported success'; else ok 'verifier failure: nonzero'; fi
expect_no_publication 'verifier failure'

# 6. --skip-cargo needs the library in the explicit target directory and packages exactly that file.
reset
if run_build -- --skip-cargo; then bad '--skip-cargo without a library reported success'; else ok '--skip-cargo without a library: nonzero'; fi
expect_no_publication '--skip-cargo without a library'
mkdir -p "$TARGET/aarch64-linux-android/release"
printf 'seeded\n' >"$TARGET/aarch64-linux-android/release/libcortex_workspace_slint_android.so"
if run_build -- --skip-cargo && [ "$(unzip -p "$APK" lib/arm64-v8a/libcortex_workspace_slint_android.so)" = seeded ]; then
    ok '--skip-cargo packages the seeded library'
else
    bad "--skip-cargo with a library failed: $(tail -n 5 "$T/run.log")"
fi

# Release does not fall back to a debug key when its signing material is missing.
reset
RELEASE="$OUT/cortex-workspace-native-release-arm64.apk"
printf 'fake keystore\n' >"$T/release.jks"
if run_build "CORTEX_ANDROID_KEYSTORE=$T/release.jks" -- --release; then
    bad 'release without a password file reported success'
else
    [ ! -e "$RELEASE" ] && [ ! -e "$RELEASE.sha256" ] &&
        ok 'missing release password: no publication' || bad 'missing release password: published'
fi
printf 'fixture password\n' >"$T/release.jks.password"
if run_build "CORTEX_ANDROID_KEYSTORE=$T/release.jks" -- --release &&
   (cd "$OUT" && sha256sum -c "$(basename "$RELEASE").sha256" >/dev/null) &&
   [ ! -e "$APK" ]; then
    ok 'release publishes a separate verified archive'
else
    bad "release path failed: $(tail -n 5 "$T/run.log")"
fi

# 7. The content check rejects an entry that differs from, or is missing in, the archive.
# shellcheck source=apk-lib.sh
. "$here/apk-lib.sh"
mkdir -p "$T/zip/lib" && printf 'one\n' >"$T/zip/lib/a.so" && printf 'two\n' >"$T/other.so"
(cd "$T/zip" && zip -q "$T/t.zip" lib/a.so)
apk_entry_matches "$T/t.zip" lib/a.so "$T/zip/lib/a.so" "$T" 2>/dev/null && ok 'entry check: identical entry accepted' || bad 'entry check: identical entry rejected'
apk_entry_matches "$T/t.zip" lib/a.so "$T/other.so" "$T" 2>/dev/null && bad 'entry check: differing entry accepted' || ok 'entry check: differing entry rejected'
apk_entry_matches "$T/t.zip" lib/missing.so "$T/other.so" "$T" 2>/dev/null && bad 'entry check: missing entry accepted' || ok 'entry check: missing entry rejected'

# 8. apk_publish verifies the staged archive and its sidecar before either published name exists, and
# every failure leaves neither published name (nor staging) behind. Faults are injected by shell
# functions that shadow sha256sum and mv inside a subshell; each case also asserts that its injected
# branch was reached, and the verification boundary is observed from outside apk_publish. The
# ownership cases further down use the real mv and mktemp against real directories: the shadow
# functions only record what the real commands did (MVLOG: destination base name and exit status of
# each move; STAGE, STAGEMODE: the staging directory mktemp allocated and its mode).
SRC="$T/src"
OBS="$T/observed"
HIT="$T/hit"
MVLOG="$T/mvlog"
STAGE="$T/stage"
STAGEMODE="$T/stagemode"
Z64=$(printf '%064d' 0)
mkdir -p "$SRC"
# run_publish MODE DEST_DIR [SIGNED]: apk_publish SIGNED to DEST_DIR/final.apk with one injected fault.
#   digest-fail     sha256sum fails without output     digest-partial  digest line printed, then nonzero
#   digest-wrong    a well-formed digest of other bytes rename-apk      the rename to final.apk fails
#   rename-sidecar  the rename to final.apk.sha256 fails  alloc-fail      mktemp fails (no directory is made)
#   (any other mode: no fault; the real mv and mktemp run)
run_publish() {
    _mode=$1 _pdir=$2 _signed=${3:-$SRC/signed.apk}
    : >"$OBS"
    : >"$HIT"
    : >"$MVLOG"
    : >"$STAGE"
    : >"$STAGEMODE"
    (
        sha256sum() {
            if [ "${1:-}" = -c ]; then
                # The verification boundary: what the published names hold while the real verifier
                # runs: neither exists, only the older (seeded) pair, or something new.
                _state=neither
                for _name in final.apk final.apk.sha256; do
                    [ -e "$_pdir/$_name" ] || continue
                    if [ "$(cat "$_pdir/$_name")" = old ] && [ "$_state" != new ]; then _state=old; else _state=new; fi
                done
                echo "$_state" >>"$OBS"
                command sha256sum "$@"
                return
            fi
            case $_mode in
                digest-fail) echo hit >>"$HIT"; return 1 ;;
                digest-partial) echo hit >>"$HIT"; printf '%s  -\n' "$Z64"; return 1 ;;
                digest-wrong) echo hit >>"$HIT"; printf '%s  -\n' "$Z64"; return 0 ;;
            esac
            command sha256sum "$@"
        }
        mv() {
            for _last; do :; done
            case "$_mode:$_last" in
                "rename-apk:$_pdir/final.apk" | "rename-sidecar:$_pdir/final.apk.sha256")
                    echo hit >>"$HIT"; echo "${_last##*/} 1" >>"$MVLOG"; return 1 ;;
            esac
            command mv "$@"
            _mv_status=$?
            echo "${_last##*/} $_mv_status" >>"$MVLOG"
            return "$_mv_status"
        }
        mktemp() {
            if [ "$_mode" = alloc-fail ]; then echo hit >>"$HIT"; return 1; fi
            _made=$(command mktemp "$@") || return
            printf '%s\n' "$_made" >"$STAGE"
            stat -c %a -- "$_made" >"$STAGEMODE"
            printf '%s\n' "$_made"
        }
        apk_publish "$_signed" "$_pdir/final.apk"
    ) >"$T/publish.out" 2>&1
}
listing() { LC_ALL=C ls -A "$1" | tr '\n' ' '; }
expect_listing() {
    if [ "$(listing "$1")" = "$2" ]; then ok "$3: directory holds exactly [$2]"; else bad "$3: directory holds [$(listing "$1")], expected [$2]"; fi
}
observed() { tr '\n' ' ' <"$OBS"; }
mvlog() { tr '\n' ' ' <"$MVLOG"; }
# expect_stage_gone LABEL: the private staging directory mktemp allocated for the last run is gone.
expect_stage_gone() {
    _stage=$(cat "$STAGE")
    if [ -n "$_stage" ] && [ ! -e "$_stage" ]; then ok "$1: its staging directory was removed"; else bad "$1: staging directory [$_stage] missing from the record or still present"; fi
}
# publish_fails MODE LABEL OBSERVED [seed]: a failed publication with an unrelated file present, in a fresh
# directory or (seed) one that already holds an older pair, which must not look current afterwards.
publish_fails() {
    _d="$T/pub-$1${4:+-seeded}"
    rm -rf "$_d" && mkdir -p "$_d"
    printf 'unrelated\n' >"$_d/keep.txt"
    if [ -n "${4:-}" ]; then
        printf 'old\n' >"$_d/final.apk"
        printf 'old\n' >"$_d/final.apk.sha256"
    fi
    printf 'apk-bytes\n' >"$SRC/signed.apk"
    if run_publish "$1" "$_d"; then bad "$2: apk_publish reported success"; else ok "$2: nonzero"; fi
    if [ -s "$HIT" ]; then ok "$2: the injected fault was reached"; else bad "$2: the injected fault was never reached"; fi
    if [ "$(observed)" = "$3" ]; then ok "$2: verifier saw [$3]"; else bad "$2: verifier saw [$(observed)], expected [$3]"; fi
    expect_listing "$_d" 'keep.txt ' "$2"
    expect_stage_gone "$2"
}
# publish_succeeds LABEL DEST_DIR OBSERVED [SIGNED]: a healthy publication; the sidecar is checked by the real verifier.
publish_succeeds() {
    if run_publish none "$2" "${4:-$SRC/signed.apk}"; then ok "$1: zero"; else bad "$1: failed: $(cat "$T/publish.out")"; fi
    if [ "$(observed)" = "$3" ]; then ok "$1: verifier saw [$3] (the new pair was not published yet)"; else bad "$1: verifier saw [$(observed)], expected [$3]"; fi
    if [ "$(cat "$2/final.apk")" = 'apk-bytes' ] && (cd "$2" && sha256sum -c final.apk.sha256 >/dev/null 2>&1); then
        ok "$1: published bytes match the sidecar"
    else
        bad "$1: published bytes or sidecar wrong"
    fi
    _want=$(printf 'apk-bytes\n' | sha256sum)
    if [ "$(cat "$2/final.apk.sha256")" = "${_want%% *}  final.apk" ]; then ok "$1: sidecar records the base name"; else bad "$1: sidecar content wrong"; fi
}

publish_fails digest-fail 'digest failure' ''
publish_fails digest-partial 'partial digest with nonzero status' ''
publish_fails digest-fail 'digest failure over an older pair' '' seed
publish_fails digest-wrong 'well-formed wrong digest' 'neither '
publish_fails rename-apk 'first final rename failure' 'neither '
publish_fails rename-sidecar 'second final rename failure' 'neither '
publish_fails digest-wrong 'well-formed wrong digest over an older pair' 'old ' seed
publish_fails rename-apk 'first final rename failure over an older pair' 'old ' seed
publish_fails rename-sidecar 'second final rename failure over an older pair' 'old ' seed

rm -rf "$T/pub-ok" && mkdir -p "$T/pub-ok" && printf 'unrelated\n' >"$T/pub-ok/keep.txt"
printf 'apk-bytes\n' >"$SRC/signed.apk"
publish_succeeds 'publish' "$T/pub-ok" 'neither '
expect_listing "$T/pub-ok" 'final.apk final.apk.sha256 keep.txt ' 'publish'
[ ! -e "$SRC/signed.apk" ] && ok 'publish: the staged archive was consumed' || bad 'publish: the staged archive is still there'

# Replacement: an older pair is replaced by the new one.
rm -rf "$T/pub-replace" && mkdir -p "$T/pub-replace"
printf 'old\n' >"$T/pub-replace/final.apk" && printf 'old\n' >"$T/pub-replace/final.apk.sha256"
printf 'apk-bytes\n' >"$SRC/signed.apk"
publish_succeeds 'replacement' "$T/pub-replace" 'old '
expect_listing "$T/pub-replace" 'final.apk final.apk.sha256 ' 'replacement'

# 8b. Ownership of what apk_publish touches, with the real mv and mktemp on real directories (the
# shadows above only record). snapshot DIR lists every entry below DIR with its type and mode plus
# the digest of every file, sorted; expect_delta compares two snapshots.
snapshot() {
    (
        cd "$1" || exit 1
        {
            LC_ALL=C find . -mindepth 1 -printf '%p %y %m\n'
            LC_ALL=C find . -type f -exec sha256sum {} +
        } | LC_ALL=C sort
    )
}
# expect_delta LABEL BEFORE DIR LOST ADDED: against the BEFORE snapshot, DIR lost only entries named by
# the extended regex LOST and gained only entries named by ADDED ('-' = no entry may differ).
expect_delta() {
    snapshot "$3" >"$T/snap.after"
    _lost=$(LC_ALL=C comm -23 "$2" "$T/snap.after")
    _added=$(LC_ALL=C comm -13 "$2" "$T/snap.after")
    if [ "$4" != - ]; then
        _lost=$(printf '%s\n' "$_lost" | grep -Ev "^\./($4) [a-z] [0-9]+\$|^[0-9a-f]{64}  \./($4)\$" || true)
    fi
    if [ "$5" != - ]; then
        _added=$(printf '%s\n' "$_added" | grep -Ev "^\./($5) [a-z] [0-9]+\$|^[0-9a-f]{64}  \./($5)\$" || true)
    fi
    if [ -z "$_lost" ] && [ -z "$_added" ]; then
        ok "$1: pre-existing entries intact, only the expected names changed"
    else
        bad "$1: unexpected change; lost [$(printf '%s' "$_lost" | tr '\n' '|')] added [$(printf '%s' "$_added" | tr '\n' '|')]"
    fi
}
# seed_guarded DIR: an unrelated file plus directories that look like the staging directory of any
# earlier scheme (the old PID-derived name of this shell, and an arbitrary suffix), each holding a sentinel.
seed_guarded() {
    mkdir -p "$1/.final.apk.publish.$$" "$1/.final.apk.publish.abcdef"
    printf 'unrelated\n' >"$1/keep.txt"
    printf 'guard-pid\n' >"$1/.final.apk.publish.$$/sentinel"
    printf 'guard-other\n' >"$1/.final.apk.publish.abcdef/sentinel"
}
seed_old_pair() { printf 'old\n' >"$1/final.apk" && printf 'old\n' >"$1/final.apk.sha256"; }

# Staging is a fresh private directory: mode 0700, beside the final names, removed afterwards, and a
# pre-existing directory that carries a staging-like name (including the old PID name) survives.
_d="$T/guard-ok"
rm -rf "$_d" && mkdir -p "$_d" && seed_guarded "$_d"
printf 'apk-bytes\n' >"$SRC/signed.apk"
snapshot "$_d" >"$T/snap.before"
publish_succeeds 'staging-like directories present' "$_d" 'neither '
expect_delta 'staging-like directories present' "$T/snap.before" "$_d" - 'final\.apk(\.sha256)?'
[ "$(cat "$STAGEMODE")" = 700 ] && ok 'staging directory was created with mode 0700' || bad "staging directory mode was [$(cat "$STAGEMODE")]"
_stage=$(cat "$STAGE")
case "$_stage" in
    "$_d"/.final.apk.publish.??????) ok 'staging directory is a fresh sibling of the final names' ;;
    *) bad "staging directory [$_stage] is not a fresh sibling of the final names" ;;
esac
[ "$_stage" != "$_d/.final.apk.publish.$$" ] && [ "$_stage" != "$_d/.final.apk.publish.abcdef" ] && ok 'staging did not reuse an existing directory' || bad 'staging reused an existing directory'
expect_stage_gone 'staging-like directories present'

# collide LABEL OBSTACLE MVLOG [old]: a directory holding one sentinel occupies OBSTACLE (final.apk or
# final.apk.sha256) and the real mv runs. apk_publish must fail, MVLOG records which moves were
# attempted and how they ended, the obstacle keeps exactly its sentinel (nothing nested into it), and
# nothing else changes, except that an older regular-file pair (old) is removed from its own names.
collide() {
    _d="$T/collide-$1"
    rm -rf "$_d" && mkdir -p "$_d" && seed_guarded "$_d"
    mkdir "$_d/$2" && printf 'sentinel\n' >"$_d/$2/sentinel"
    case "${4:-}" in
        old-apk) printf 'old\n' >"$_d/final.apk" ;;
        old-sidecar) printf 'old\n' >"$_d/final.apk.sha256" ;;
    esac
    printf 'apk-bytes\n' >"$SRC/signed.apk"
    snapshot "$_d" >"$T/snap.before"
    if run_publish none "$_d"; then bad "$1: apk_publish reported success with $2 occupied by a directory"; else ok "$1: nonzero"; fi
    if [ "$(mvlog)" = "$3" ]; then ok "$1: the real moves were [$3]"; else bad "$1: the real moves were [$(mvlog)], expected [$3]"; fi
    if [ "$(cat "$_d/$2/sentinel" 2>/dev/null)" = sentinel ] && [ "$(listing "$_d/$2")" = 'sentinel ' ]; then
        ok "$1: the occupied $2 holds exactly its sentinel (nothing was moved into it)"
    else
        bad "$1: the occupied $2 holds [$(listing "$_d/$2")]"
    fi
    case "${4:-}" in
        old-apk) expect_delta "$1" "$T/snap.before" "$_d" 'final\.apk' - ;;
        old-sidecar) expect_delta "$1" "$T/snap.before" "$_d" 'final\.apk\.sha256' - ;;
        *) expect_delta "$1" "$T/snap.before" "$_d" - - ;;
    esac
    [ -f "$SRC/signed.apk" ] && ok "$1: the signed archive was not consumed" || bad "$1: the signed archive was consumed"
    expect_stage_gone "$1"
}
collide 'directory at the archive name' final.apk 'final.apk 1 '
collide 'directory at the sidecar name' final.apk.sha256 'final.apk 0 final.apk.sha256 1 '
collide 'directory at the sidecar name over an older archive' final.apk.sha256 'final.apk 0 final.apk.sha256 1 ' old-apk
collide 'directory at the archive name beside an older sidecar' final.apk 'final.apk 1 ' old-sidecar

# alloc_fails LABEL MODE [old]: the staging directory cannot be allocated (mktemp fails). Nothing may
# be deleted or created: the guarded directories stay, no staging path is touched; an older
# regular-file pair, if present, still must not look current.
alloc_fails() {
    _d="$T/alloc-$1"
    rm -rf "$_d" && mkdir -p "$_d" && seed_guarded "$_d"
    [ -z "${3:-}" ] || seed_old_pair "$_d"
    printf 'apk-bytes\n' >"$SRC/signed.apk"
    snapshot "$_d" >"$T/snap.before"
    if run_publish "$2" "$_d"; then bad "$1: apk_publish reported success"; else ok "$1: nonzero"; fi
    grep -q 'Could not create a staging directory' "$T/publish.out" && ok "$1: allocation failure reported" || bad "$1: no allocation failure message"
    if [ -z "$(cat "$STAGE")" ]; then ok "$1: no staging directory was allocated"; else bad "$1: a staging directory was allocated"; fi
    if [ -z "${3:-}" ]; then
        expect_delta "$1" "$T/snap.before" "$_d" - -
    else
        expect_delta "$1" "$T/snap.before" "$_d" 'final\.apk(\.sha256)?' -
    fi
}
alloc_fails 'mktemp failure' alloc-fail
alloc_fails 'mktemp failure over an older pair' alloc-fail old
if [ "$(id -u)" -ne 0 ]; then
    # A genuine allocation failure: the output directory cannot be written, so the real mktemp fails.
    _d="$T/alloc-readonly"
    rm -rf "$_d" && mkdir -p "$_d" && seed_guarded "$_d"
    printf 'apk-bytes\n' >"$SRC/signed.apk"
    chmod 555 "$_d"
    snapshot "$_d" >"$T/snap.before"
    if run_publish none "$_d"; then _ro=succeeded; else _ro=failed; fi
    chmod 755 "$_d"
    [ "$_ro" = failed ] && ok 'read-only output directory: nonzero' || bad 'read-only output directory: apk_publish reported success'
    grep -q 'Could not create a staging directory' "$T/publish.out" && ok 'read-only output directory: allocation failure reported' || bad 'read-only output directory: no allocation failure message'
    expect_delta 'read-only output directory' "$T/snap.before" "$_d" - -
else
    note 'skip - read-only output directory case (running as root)'
fi

# A literal backslash in the output directory: the archive is staged there, as build-apk.sh does.
BS="$T/back\\slash"
rm -rf "$BS" && mkdir -p "$BS/stage"
printf 'apk-bytes\n' >"$BS/stage/signed.apk"
publish_succeeds 'backslash directory' "$BS" 'neither ' "$BS/stage/signed.apk"
expect_listing "$BS" 'final.apk final.apk.sha256 stage ' 'backslash directory'

# 9. The whole script publishes into an output directory with a literal backslash.
OUT_SAVED=$OUT APK_SAVED=$APK
OUT="$T/back\\slash/out" APK="$T/back\\slash/out/cortex-workspace-native-debug-arm64.apk"
reset
if run_build -- ; then
    [ -f "$APK" ] && (cd "$OUT" && sha256sum -c "$(basename "$APK").sha256" >/dev/null 2>&1) \
        && ok 'backslash output directory: APK and matching digest' || bad 'backslash output directory: archive or digest wrong'
else
    bad "backslash output directory: build failed: $(tail -n 5 "$T/run.log")"
fi
reset
OUT=$OUT_SAVED APK=$APK_SAVED

if [ "$failures" -eq 0 ]; then note 'all cases held'; exit 0; fi
note "$failures case(s) failed"
exit 1

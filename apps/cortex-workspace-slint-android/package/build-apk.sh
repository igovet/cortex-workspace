#!/bin/sh
# Build the native Slint APK without Gradle. Public entry point: scripts/build-android-native-apk.sh.
#
# Usage: build-apk.sh [--release] [--x86_64] [--skip-cargo]
#   --release     sign with the owner's Android release key
#   --x86_64      also build and package x86_64-linux-android (for emulators)
#   --skip-cargo  reuse the libraries in the explicitly selected target directory
#
# Inputs: pinned Rust toolchain, Android SDK/NDK/build-tools, JDK 17, zip and Kotlin compiler
# jars (KOTLIN_LIB_DIR or the existing Gradle 8.14.3 distribution's lib directory).
# Output: CORTEX_SLINT_ANDROID_OUT (default .workspace-build/slint-android).
# Release signing: CORTEX_ANDROID_KEYSTORE (default ~/.config/cortex-workspace/android/release.jks),
# CORTEX_ANDROID_KEY_ALIAS (default cortex-workspace), and <keystore>.password or
# CORTEX_ANDROID_KEYSTORE_PASSWORD. No password is passed in the argument vector.
set -eu
set +x
root=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
here="$root/apps/cortex-workspace-slint-android/package"
fail() { printf '%s\n' "$*" >&2; exit 2; }
# shellcheck source=apk-lib.sh
. "$here/apk-lib.sh"

abis=aarch64 skip_cargo= mode=debug
for arg do
    case "$arg" in
        --release) mode=release ;;
        --x86_64) abis="aarch64 x86_64" ;;
        --skip-cargo) skip_cargo=1 ;;
        -h|--help) sed -n '2,/^set -eu$/{/^set -eu$/!p;}' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) fail "Unknown option: $arg" ;;
    esac
done

cd "$root"
cargo="$HOME/.cargo/bin/cargo"
rustup="$HOME/.cargo/bin/rustup"
[ -x "$cargo" ] && [ -x "$rustup" ] || fail 'No Rust toolchain under ~/.cargo/bin.'
for tool in java keytool zip unzip cmp sha256sum timeout; do
    command -v "$tool" >/dev/null 2>&1 || fail "$tool not found."
done
ANDROID_HOME=${ANDROID_HOME:-$HOME/Android/Sdk}
[ -d "$ANDROID_HOME" ] || fail "Android SDK not found at $ANDROID_HOME (set ANDROID_HOME)."
if [ -z "${NDK_HOME:-}" ]; then
    NDK_HOME=$(ls -d "$ANDROID_HOME"/ndk/*/ 2>/dev/null | sort -V | tail -n 1)
    NDK_HOME=${NDK_HOME%/}
fi
[ -n "$NDK_HOME" ] && [ -d "$NDK_HOME" ] || fail "No Android NDK under $ANDROID_HOME/ndk (set NDK_HOME)."
if [ -z "${BUILD_TOOLS_DIR:-}" ]; then
    BUILD_TOOLS_DIR=$(ls -d "$ANDROID_HOME"/build-tools/*/ 2>/dev/null | sort -V | tail -n 1)
    BUILD_TOOLS_DIR=${BUILD_TOOLS_DIR%/}
fi
for tool in aapt2 d8 zipalign apksigner; do
    [ -x "$BUILD_TOOLS_DIR/$tool" ] || fail "No $tool in build-tools ($BUILD_TOOLS_DIR)."
done
platform=$(ls -d "$ANDROID_HOME"/platforms/android-*/ 2>/dev/null | sort -V | tail -n 1)
platform=${platform%/}
android_jar="$platform/android.jar"
[ -f "$android_jar" ] || fail 'No platform android.jar under the Android SDK.'
platform_api=${platform##*android-}
if [ -z "${KOTLIN_LIB_DIR:-}" ]; then
    KOTLIN_LIB_DIR=$(ls -d "$HOME"/.gradle/wrapper/dists/gradle-8.14.3-bin/*/gradle-8.14.3/lib 2>/dev/null | head -n 1 || true)
fi
[ -n "$KOTLIN_LIB_DIR" ] && [ -d "$KOTLIN_LIB_DIR" ] || fail 'No Gradle lib directory with the Kotlin compiler (set KOTLIN_LIB_DIR).'
kt_class_path=
for pattern in kotlin-compiler-embeddable kotlin-stdlib kotlin-script-runtime kotlin-reflect \
    kotlin-daemon-embeddable trove4j annotations kotlinx-coroutines-core-jvm; do
    jar=$(ls "$KOTLIN_LIB_DIR"/"$pattern"-[0-9]*.jar 2>/dev/null | head -n 1 || true)
    [ -n "$jar" ] || fail "No $pattern jar in $KOTLIN_LIB_DIR."
    kt_class_path="$kt_class_path${kt_class_path:+:}$jar"
    case "$pattern" in kotlin-stdlib) kotlin_stdlib=$jar ;; esac
done

min_sdk=26 target_sdk=$platform_api
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
[ -n "$version" ] || version=0.0.0

tc="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
[ -x "$tc/llvm-ar" ] || fail "The NDK has no llvm toolchain at $tc."
installed=$("$rustup" target list --installed)

target_dir=${CORTEX_SLINT_ANDROID_TARGET_DIR:-$root/target}
case "$target_dir" in /*) ;; *) fail 'CORTEX_SLINT_ANDROID_TARGET_DIR must be an absolute path.' ;; esac
out=${CORTEX_SLINT_ANDROID_OUT:-$root/.workspace-build/slint-android}
case "$out" in /*) ;; *) fail 'CORTEX_SLINT_ANDROID_OUT must be an absolute path.' ;; esac
[ ! -L "$root/.workspace-build" ] && [ ! -L "$out" ] || fail 'Build output must not be a symlink.'
umask 022
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd -P)
case "$abis" in *x86_64*) suffix=arm64-x86_64 ;; *) suffix=arm64 ;; esac
apk="$out/cortex-workspace-native-$mode-$suffix.apk"
# A failed run must not leave the previous archive or digest looking current.
rm -f "$apk" "$apk.sha256" "$apk.idsig"
work=$(mktemp -d "$out/.apk-build.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p "$work/stage" "$work/kotlin-classes" "$work/dex" "$work/tmp"
export LC_ALL=C TZ=UTC TMPDIR="$work/tmp" TMP="$work/tmp" TEMP="$work/tmp"
export JAVA_TOOL_OPTIONS="${JAVA_TOOL_OPTIONS:+$JAVA_TOOL_OPTIONS }-Djava.io.tmpdir=\"$work/tmp\""

if [ "$mode" = release ]; then
    keystore=${CORTEX_ANDROID_KEYSTORE:-$HOME/.config/cortex-workspace/android/release.jks}
    alias=${CORTEX_ANDROID_KEY_ALIAS:-cortex-workspace}
    [ -r "$keystore" ] || fail "Release signing key not readable at $keystore."
    if [ -n "${CORTEX_ANDROID_KEYSTORE_PASSWORD:-}" ]; then
        export CORTEX_ANDROID_KEYSTORE_PASSWORD
        pass=env:CORTEX_ANDROID_KEYSTORE_PASSWORD
    else
        [ -s "$keystore.password" ] && [ -r "$keystore.password" ] || fail 'Release signing password file missing or unreadable.'
        pass="file:$keystore.password"
    fi
else
    keystore=${CORTEX_ANDROID_DEBUG_KEYSTORE:-$HOME/.android/debug.keystore}
    if [ ! -f "$keystore" ]; then
        keystore="$out/debug.keystore"
        if [ ! -f "$keystore" ]; then
            keytool -genkeypair -keystore "$work/debug.keystore" -storepass android \
                -keypass android \
                -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 \
                -dname 'CN=Android Debug,O=Android,C=US' >/dev/null
            mv -- "$work/debug.keystore" "$keystore"
        fi
    fi
    alias=androiddebugkey
    pass=pass:android
fi

if [ -z "$skip_cargo" ]; then
    for abi in $abis; do
        case "$abi" in
            aarch64) triple=aarch64-linux-android upper=AARCH64_LINUX_ANDROID lower=aarch64_linux_android ;;
            x86_64) triple=x86_64-linux-android upper=X86_64_LINUX_ANDROID lower=x86_64_linux_android ;;
        esac
        printf '%s\n' "$installed" | grep -qx "$triple" || fail "Rust target $triple is not installed: run 'rustup target add $triple' in $root."
        # The packaged library must come from this cargo run: remove the previous one first.
        rm -f "$target_dir/$triple/release/libcortex_workspace_slint_android.so"
        clang="$tc/${triple}${min_sdk}-clang"
        env "CC_$lower=$clang" "CXX_$lower=$clang++" "AR_$lower=$tc/llvm-ar" \
            "CARGO_TARGET_${upper}_LINKER=$clang" "ANDROID_NDK_ROOT=$NDK_HOME" "ANDROID_NDK_HOME=$NDK_HOME" \
            ANDROID_HOME="$ANDROID_HOME" \
            timeout --kill-after=5 1140 "$cargo" build --locked --offline --release --target "$triple" -p cortex-workspace-slint-android \
            --manifest-path "$root/Cargo.toml" --target-dir "$target_dir"
    done
fi

# Every library comes from the one explicit target directory; a missing one is a failure.
for abi in $abis; do
    case "$abi" in
        aarch64) triple=aarch64-linux-android ;;
        x86_64) triple=x86_64-linux-android ;;
    esac
    apk_cargo_artifact "$target_dir" "$triple" >/dev/null || exit 2
done

# Kotlin wrappers: compiled against android.jar, then dexed together with the Kotlin runtime. The
# compiler's own exit status decides; a stale or partial class directory never does.
apk_run_logged "$work/kotlin.log" java -cp "$kt_class_path" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler \
    -no-stdlib -no-reflect -jvm-target 1.8 -cp "$android_jar:$kotlin_stdlib" -d "$work/kotlin-classes" \
    "$here/kotlin/dev/cortex/workspace/slint" || fail 'Kotlin compilation failed.'
(
    cd "$work/kotlin-classes"
    find . -name '*.class' | sort > "$work/dex/classes.list"
    [ -s "$work/dex/classes.list" ] || fail 'Kotlin compilation produced no classes.'
    "$BUILD_TOOLS_DIR/d8" --release --min-api "$min_sdk" --lib "$android_jar" --output "$work/dex" \
        @"$work/dex/classes.list" "$kotlin_stdlib"
)
[ -f "$work/dex/classes.dex" ] || fail 'd8 produced no classes.dex.'

# Resources and manifest.
mkdir "$work/res"
"$BUILD_TOOLS_DIR/aapt2" compile -o "$work/res" "$here/res/drawable/ic_stat_cortex.xml"
icon="$work/res/drawable_ic_stat_cortex.xml.flat"
[ -f "$icon" ] || fail 'aapt2 produced no notification icon.'
"$BUILD_TOOLS_DIR/aapt2" link -o "$work/stage/base.apk" -I "$android_jar" \
    --manifest "$here/AndroidManifest.xml" --min-sdk-version "$min_sdk" --target-sdk-version "$target_sdk" \
    --version-code 1 --version-name "$version" "$icon"

cd "$work/stage"
for abi in $abis; do
    case "$abi" in
        aarch64) triple=aarch64-linux-android dir=arm64-v8a ;;
        x86_64) triple=x86_64-linux-android dir=x86_64 ;;
    esac
    lib=$(apk_cargo_artifact "$target_dir" "$triple") || exit 2
    mkdir -p "lib/$dir"
    cp "$lib" "lib/$dir/"
    # Stored, not compressed: the library is mapped from the APK (extractNativeLibs=false).
    touch -t 198001010000 "lib/$dir/libcortex_workspace_slint_android.so"
    zip -q -0 -X base.apk "lib/$dir/libcortex_workspace_slint_android.so"
done
cp "$work/dex/classes.dex" classes.dex
# aapt2 generates a fixed manifest timestamp; normalize the entries added by Info-ZIP as well.
touch -t 198001010000 classes.dex
zip -q -X base.apk classes.dex

# 16 KB page alignment for the stored libraries (Android 15+ devices with 16 KB pages).
rm -f aligned.apk
"$BUILD_TOOLS_DIR/zipalign" -f -P 16 4 base.apk aligned.apk
"$BUILD_TOOLS_DIR/zipalign" -c -P 16 4 aligned.apk

# The release key uses the keystore password. Let apksigner reuse that password:
# a second file: argument would consume a second line from the same password file.
if [ "$mode" = release ]; then
    "$BUILD_TOOLS_DIR/apksigner" sign --ks "$keystore" --ks-pass "$pass" \
        --ks-key-alias "$alias" --v4-signing-enabled false --out signed.apk aligned.apk \
        </dev/null >"$work/sign.log" 2>&1 || fail 'Release signing failed; check the configured key, alias and password.'
else
    "$BUILD_TOOLS_DIR/apksigner" sign --ks "$keystore" --ks-pass "$pass" --key-pass "$pass" \
        --ks-key-alias "$alias" --v4-signing-enabled false --out signed.apk aligned.apk
fi

# Verify the exact archive that will be published: signature, alignment and packaged bytes.
apk_verify_signature "$BUILD_TOOLS_DIR/apksigner" signed.apk || fail 'The signed archive did not verify.'
"$BUILD_TOOLS_DIR/zipalign" -c -P 16 4 signed.apk || fail 'The signed archive is not 16 KB aligned.'
for abi in $abis; do
    case "$abi" in
        aarch64) triple=aarch64-linux-android dir=arm64-v8a ;;
        x86_64) triple=x86_64-linux-android dir=x86_64 ;;
    esac
    lib=$(apk_cargo_artifact "$target_dir" "$triple") || exit 2
    apk_entry_matches signed.apk "lib/$dir/libcortex_workspace_slint_android.so" "$lib" "$work/stage" \
        || fail "The packaged $dir library is not the cargo artifact."
done
apk_entry_matches signed.apk classes.dex "$work/dex/classes.dex" "$work/stage" || fail 'The packaged classes.dex is not the d8 output.'
unzip -Z1 signed.apk | grep -qx 'AndroidManifest.xml' || fail 'The signed archive has no AndroidManifest.xml.'

apk_publish "$work/stage/signed.apk" "$apk" || fail 'Publishing the verified archive failed.'
printf 'APK: %s\nSize: %s bytes\n' "$apk" "$(wc -c <"$apk")"

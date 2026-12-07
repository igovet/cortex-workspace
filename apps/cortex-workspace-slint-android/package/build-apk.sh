#!/bin/sh
# Build the native Slint Android spike into one debug-signed APK, without Gradle.
#
# Usage: apps/cortex-workspace-slint-android/package/build-apk.sh [--x86_64] [--skip-cargo]
#   --x86_64      also build and package x86_64-linux-android (emulator image)
#   --skip-cargo  reuse the libraries already built under the target directory
#
# Route: cargo (NDK clang as linker) -> Kotlin wrappers (kotlinc from a Gradle distribution's lib
# directory, then d8) -> aapt2 link of the manifest -> libraries and classes.dex added to the zip
# -> zipalign (16 KB for the stored .so files) -> apksigner with the Android debug key -> the
# signature, the alignment and the packaged libraries are verified on the signed archive, and only
# then is it published together with its SHA-256 file.
# Nothing is installed system-wide; output goes to the git-ignored .workspace-build/slint-android.
# A failing step (cargo, Kotlin, d8, aapt2, zipalign, apksigner, any check) exits nonzero and leaves
# no published APK or digest behind.
#
# Environment: CORTEX_SLINT_ANDROID_TARGET_DIR is the one cargo target directory (passed as
# --target-dir; default <checkout>/target); the libraries are packaged from there and the stale
# ones are removed before cargo runs. CORTEX_SLINT_ANDROID_OUT is the output directory.
#
# Needs (a missing one exits 2): cargo with the pinned toolchain and the Android target(s), the
# Android SDK (ANDROID_HOME, default ~/Android/Sdk) with an NDK (NDK_HOME, default the newest) and
# build-tools (BUILD_TOOLS_DIR, default the newest) with aapt2, d8, zipalign and apksigner, the
# platform android.jar, a JDK 17 (java, keytool), zip, and a Gradle distribution's lib directory
# that holds the Kotlin compiler jars (KOTLIN_LIB_DIR, default the one under ~/.gradle/wrapper).
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
here="$root/apps/cortex-workspace-slint-android/package"
fail() { printf '%s\n' "$*" >&2; exit 2; }
# shellcheck source=apk-lib.sh
. "$here/apk-lib.sh"

abis=aarch64 skip_cargo=
for arg do
    case "$arg" in
        --x86_64) abis="aarch64 x86_64" ;;
        --skip-cargo) skip_cargo=1 ;;
        -h|--help) sed -n '2,/^set -eu$/{/^set -eu$/!p;}' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) fail "Unknown option: $arg" ;;
    esac
done

command -v cargo >/dev/null 2>&1 || PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
command -v cargo >/dev/null 2>&1 || fail 'cargo not found.'
for tool in java keytool zip unzip cmp sha256sum; do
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
installed=$(cd "$root" && rustup target list --installed 2>/dev/null || true)

target_dir=${CORTEX_SLINT_ANDROID_TARGET_DIR:-$root/target}
case "$target_dir" in /*) ;; *) fail 'CORTEX_SLINT_ANDROID_TARGET_DIR must be an absolute path.' ;; esac
out=${CORTEX_SLINT_ANDROID_OUT:-$root/.workspace-build/slint-android}
case "$out" in /*) ;; *) fail 'CORTEX_SLINT_ANDROID_OUT must be an absolute path.' ;; esac
[ ! -L "$root/.workspace-build" ] && [ ! -L "$out" ] || fail 'Build output must not be a symlink.'
umask 022
rm -rf "$out/stage" "$out/kotlin-classes" "$out/dex"
mkdir -p "$out/stage" "$out/kotlin-classes" "$out/dex"
case "$abis" in *x86_64*) suffix=arm64-x86_64 ;; *) suffix=arm64 ;; esac
apk="$out/cortex-workspace-slint-spike-debug-$suffix.apk"
# A failed run must not leave the previous archive or digest looking current.
rm -f "$apk" "$apk.sha256" "$apk.idsig"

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
            cargo build --locked --offline --release --target "$triple" -p cortex-workspace-slint-android \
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
apk_run_logged "$out/kotlin.log" java -cp "$kt_class_path" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler \
    -no-stdlib -no-reflect -jvm-target 1.8 -cp "$android_jar:$kotlin_stdlib" -d "$out/kotlin-classes" \
    "$here/kotlin" || fail 'Kotlin compilation failed.'
find "$out/kotlin-classes" -name '*.class' | grep -q . || fail 'Kotlin compilation produced no classes.'
find "$out/kotlin-classes" -name '*.class' > "$out/dex/classes.list"
# shellcheck disable=SC2046
"$BUILD_TOOLS_DIR/d8" --release --min-api "$min_sdk" --lib "$android_jar" --output "$out/dex" \
    $(cat "$out/dex/classes.list") "$kotlin_stdlib"
[ -f "$out/dex/classes.dex" ] || fail 'd8 produced no classes.dex.'

# Resources and manifest.
"$BUILD_TOOLS_DIR/aapt2" link -o "$out/stage/base.apk" -I "$android_jar" \
    --manifest "$here/AndroidManifest.xml" --min-sdk-version "$min_sdk" --target-sdk-version "$target_sdk" \
    --version-code 1 --version-name "$version" --rename-manifest-package dev.cortex.workspace.slintspike

cd "$out/stage"
for abi in $abis; do
    case "$abi" in
        aarch64) triple=aarch64-linux-android dir=arm64-v8a ;;
        x86_64) triple=x86_64-linux-android dir=x86_64 ;;
    esac
    lib=$(apk_cargo_artifact "$target_dir" "$triple") || exit 2
    mkdir -p "lib/$dir"
    cp "$lib" "lib/$dir/"
    # Stored, not compressed: the library is mapped from the APK (extractNativeLibs=false).
    zip -q -0 -X base.apk "lib/$dir/libcortex_workspace_slint_android.so"
done
cp "$out/dex/classes.dex" classes.dex
zip -q -X base.apk classes.dex

# 16 KB page alignment for the stored libraries (Android 15+ devices with 16 KB pages).
rm -f aligned.apk
"$BUILD_TOOLS_DIR/zipalign" -f -P 16 4 base.apk aligned.apk
"$BUILD_TOOLS_DIR/zipalign" -c -P 16 4 aligned.apk

# The Android debug key; created project-privately when the host has none.
keystore=${CORTEX_ANDROID_DEBUG_KEYSTORE:-$HOME/.android/debug.keystore}
if [ ! -f "$keystore" ]; then
    keystore="$out/debug.keystore"
    [ -f "$keystore" ] || keytool -genkeypair -keystore "$keystore" -storepass android -keypass android \
        -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 -dname 'CN=Android Debug,O=Android,C=US' >/dev/null
fi
rm -f signed.apk signed.apk.idsig
"$BUILD_TOOLS_DIR/apksigner" sign --ks "$keystore" --ks-pass pass:android --key-pass pass:android \
    --ks-key-alias androiddebugkey --out signed.apk aligned.apk

# Verify the exact archive that will be published: signature, alignment and packaged bytes.
apk_verify_signature "$BUILD_TOOLS_DIR/apksigner" signed.apk || fail 'The signed archive did not verify.'
"$BUILD_TOOLS_DIR/zipalign" -c -P 16 4 signed.apk || fail 'The signed archive is not 16 KB aligned.'
for abi in $abis; do
    case "$abi" in
        aarch64) triple=aarch64-linux-android dir=arm64-v8a ;;
        x86_64) triple=x86_64-linux-android dir=x86_64 ;;
    esac
    lib=$(apk_cargo_artifact "$target_dir" "$triple") || exit 2
    apk_entry_matches signed.apk "lib/$dir/libcortex_workspace_slint_android.so" "$lib" "$out/stage" \
        || fail "The packaged $dir library is not the cargo artifact."
done
apk_entry_matches signed.apk classes.dex "$out/dex/classes.dex" "$out/stage" || fail 'The packaged classes.dex is not the d8 output.'
unzip -Z1 signed.apk | grep -qx 'AndroidManifest.xml' || fail 'The signed archive has no AndroidManifest.xml.'

apk_publish "$out/stage/signed.apk" "$apk" || fail 'Publishing the verified archive failed.'
ls -l "$apk"

#!/bin/sh
# Build the native Slint APK. The default debug archive supports arm64 and x86_64.
# --release signs an arm64 archive with the Cortex Workspace release key;
# add --x86_64 to include the emulator ABI in a release build as well.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
builder="$root/apps/cortex-workspace-slint-android/package/build-apk.sh"
for arg do
    if [ "$arg" = --release ]; then
        exec sh "$builder" "$@"
    fi
done
exec sh "$builder" --x86_64 "$@"

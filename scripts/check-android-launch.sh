#!/bin/sh
# Launch one activity on the selected device and read its startup diagnostics.
set -eu

if [ "$#" -lt 3 ]; then
    printf 'Usage: %s SERIAL PACKAGE/ACTIVITY TAG:LEVEL [TAG:LEVEL ...]\n' "$0" >&2
    exit 2
fi

serial=$1
component=$2
shift 2
if [ -z "$serial" ] || ! printf '%s' "$component" | LC_ALL=C grep -zEq '^[A-Za-z0-9_.]+/[A-Za-z0-9_.$]+$'; then
    printf 'Pass an ADB serial and a package/activity component.\n' >&2
    exit 2
fi
for filter do
    if ! printf '%s' "$filter" | LC_ALL=C grep -zEq '^[A-Za-z0-9_.-]+:[VDIWEF]$'; then
        printf 'Use named log filters in TAG:LEVEL format (V, D, I, W, E or F).\n' >&2
        exit 2
    fi
done

device() {
    timeout --kill-after=5s 45s adb -s "$serial" "$@"
}

# Read the device's clock so its timezone and host clock skew do not affect the window.
since=$(device shell date '+%s.%3N')
if ! printf '%s' "$since" | LC_ALL=C grep -zEq '^[0-9]+\.[0-9]{3}$'; then
    printf 'Could not read the device timestamp for logcat.\n' >&2
    exit 1
fi

launch=$(device shell am start -W -n "'$component'")
printf '%s\n' "$launch"
if ! printf '%s\n' "$launch" | grep -Fxq 'Status: ok'; then
    printf 'Android did not confirm the launch.\n' >&2
    exit 1
fi
device logcat -t "$since" -s "$@"

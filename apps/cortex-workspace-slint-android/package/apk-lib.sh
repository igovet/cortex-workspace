#!/bin/sh
# Helpers for build-apk.sh, sourced (never executed). POSIX sh, no side effects on load.
#
# Every helper returns nonzero with a message on stderr instead of exiting, because `set -e` is
# suspended inside a function that is called from `||` or `if`; the caller decides what to do:
#     apk_cargo_artifact "$dir" "$triple" >/dev/null || exit 2

# apk_run_logged LOG CMD [ARG...]: run CMD with stdout and stderr written to LOG and return its own
# exit status. A failure prints the non-warning tail of the log; a success stays quiet. The status
# of CMD is never hidden behind a pipeline.
apk_run_logged() {
    _apk_log=$1
    shift
    "$@" >"$_apk_log" 2>&1 && return 0
    _apk_status=$?
    printf 'Command failed (exit %s): %s\n' "$_apk_status" "$1" >&2
    grep -v '^warning: ' "$_apk_log" | tail -n 40 >&2 || true
    return "$_apk_status"
}

# apk_cargo_artifact TARGET_DIR TRIPLE: print the release cdylib that a cargo build with
# `--target-dir TARGET_DIR` produces for TRIPLE; fail when it is not a regular file there.
apk_cargo_artifact() {
    _apk_lib="$1/$2/release/libcortex_workspace_slint_android.so"
    if [ -f "$_apk_lib" ] && [ ! -L "$_apk_lib" ]; then
        printf '%s\n' "$_apk_lib"
        return 0
    fi
    printf 'Cargo produced no %s under %s (it must come from this build, not another target directory).\n' \
        "libcortex_workspace_slint_android.so for $2" "$1" >&2
    return 1
}

# apk_verify_signature APKSIGNER APK: apksigner must exit 0 and report `Verifies` with the v2
# scheme; print the first lines of its report.
apk_verify_signature() {
    _apk_report=$("$1" verify --verbose --print-certs "$2" 2>&1) || {
        printf 'apksigner verify failed for %s:\n%s\n' "$2" "$_apk_report" >&2
        return 1
    }
    printf '%s\n' "$_apk_report" | grep -qx 'Verifies' || {
        printf 'apksigner did not report "Verifies" for %s:\n%s\n' "$2" "$_apk_report" >&2
        return 1
    }
    printf '%s\n' "$_apk_report" | grep -q 'APK Signature Scheme v2): true' || {
        printf 'apksigner did not verify the v2 scheme for %s:\n%s\n' "$2" "$_apk_report" >&2
        return 1
    }
    printf '%s\n' "$_apk_report" | sed -n '1,8p'
    return 0
}

# apk_entry_matches APK ENTRY FILE SCRATCH_DIR: the stored ENTRY of APK is byte-identical to FILE.
apk_entry_matches() {
    _apk_extracted="$4/entry.$$"
    unzip -p "$1" "$2" >"$_apk_extracted" 2>/dev/null || {
        printf 'The archive %s has no entry %s.\n' "$1" "$2" >&2
        rm -f "$_apk_extracted"
        return 1
    }
    if cmp -s "$_apk_extracted" "$3"; then
        rm -f "$_apk_extracted"
        return 0
    fi
    rm -f "$_apk_extracted"
    printf 'The entry %s of %s differs from %s.\n' "$2" "$1" "$3" >&2
    return 1
}

# apk_publish SIGNED FINAL: publish the verified archive SIGNED as FINAL together with FINAL.sha256
# (the file's base name, so `sha256sum -c` works in the directory).
#
# Ownership contract (supported host: GNU coreutils; one writer per output, concurrent writers to the
# same FINAL are not supported):
#   * Staging: a fresh private (mode 0700) directory is allocated with `mktemp -d` inside FINAL's own
#     directory, so the final moves stay on that filesystem. Nothing is deleted before the allocation
#     succeeds, and the only directory this function ever removes recursively is that one.
#   * Final names: both moves use `mv -T`, which treats the destination as the exact file name and
#     never as a directory to move into. A directory (or anything else that is not replaceable by a
#     regular file) at FINAL or FINAL.sha256 makes the move fail instead of nesting the file, and it
#     is left exactly as it was, contents included.
#   * Abort: only a regular file or symlink at FINAL or FINAL.sha256 is removed (the older pair, or the
#     file this call published), with a non-recursive rm; a directory there is an obstacle and stays.
#
# Fail-closed and verify-before-publish: the archive is copied into the staging directory under
# FINAL's base name, its digest is taken from the staged bytes through stdin (an absolute parent
# directory containing a backslash or newline never enters a checksum record) and the sidecar is
# written next to it. `sha256sum -c` then checks that exact staged pair; only after it passes are the
# two files moved to FINAL and FINAL.sha256 (two separate moves, not one atomic step: a reader can
# briefly see the new archive beside the older sidecar). Whenever any step fails, neither FINAL nor
# FINAL.sha256 is left as a regular file (an older pair must not look current; when the second move
# fails, the archive this call published is removed again) and the staging directory is removed. On
# success SIGNED is consumed. Nothing else is touched.
apk_publish() {
    _apk_dir=$(dirname -- "$2")
    _apk_base=$(basename -- "$2")
    _apk_pd=
    _apk_pd=$(mktemp -d -- "$_apk_dir/.$_apk_base.publish.XXXXXX") && [ -n "$_apk_pd" ] || {
        # Nothing was allocated, so there is no staging path to clean up.
        _apk_pd=
        _apk_publish_abort "$2" "" "Could not create a staging directory beside $2."
        return 1
    }
    _apk_sum=
    if cp -- "$1" "$_apk_pd/$_apk_base" \
        && cmp -s "$1" "$_apk_pd/$_apk_base" \
        && _apk_sum=$(sha256sum <"$_apk_pd/$_apk_base"); then
        _apk_sum=${_apk_sum%% *}
    else
        _apk_sum=
    fi
    case "$_apk_sum" in
        '' | *[!0-9a-f]*) _apk_sum= ;;
    esac
    if [ "${#_apk_sum}" -ne 64 ]; then
        _apk_publish_abort "$2" "$_apk_pd" "Could not compute a digest for $1."
        return 1
    fi
    # Nothing is published until the staged pair verifies.
    if ! { printf '%s  %s\n' "$_apk_sum" "$_apk_base" >"$_apk_pd/$_apk_base.sha256" \
        && (cd "$_apk_pd" && sha256sum -c "$_apk_base.sha256" >/dev/null 2>&1); }; then
        _apk_publish_abort "$2" "$_apk_pd" "The staged archive for $2 does not match its digest."
        return 1
    fi
    if mv -T -f -- "$_apk_pd/$_apk_base" "$2" && mv -T -f -- "$_apk_pd/$_apk_base.sha256" "$2.sha256"; then
        rm -rf -- "$_apk_pd"
        rm -f -- "$1"
        cat -- "$2.sha256"
        return 0
    fi
    _apk_publish_abort "$2" "$_apk_pd" "Could not publish $2 with its digest."
    return 1
}

# _apk_publish_abort FINAL STAGING_DIR MESSAGE: report, then make the two published names not look
# current and remove the staging directory. A name is removed only when it is a regular file or a
# symlink (non-recursively); a directory at either name is not ours and is left untouched. STAGING_DIR
# is empty when no directory was allocated, and is then not touched. Always returns 0.
_apk_publish_abort() {
    printf '%s\n' "$3" >&2
    for _apk_name in "$1" "$1.sha256"; do
        if [ -f "$_apk_name" ] || [ -L "$_apk_name" ]; then
            rm -f -- "$_apk_name" || true
        fi
    done
    if [ -n "$2" ]; then
        rm -rf -- "$2" || true
    fi
    return 0
}

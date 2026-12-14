#!/bin/sh
# Build (if needed) and run the Rust cortex-xtask tool: generators, package stamp, pins check, bounded no-paid suite (test-fast) and the build driver.
# Usage: scripts/cortex-xtask.sh <command> [args...]
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
. "$root/scripts/project-tmp.sh"
# Never the system /tmp: without a caller TMPDIR the project's own .tmp serves.
caller_tmp=${TMPDIR:-$(project_tmp "$root")}
. "$root/scripts/build-storage.sh"
umask 022
test_tmp=
if [ "${1:-}" = test-fast ]; then
    caller_tmp=$(realpath -e -- "$caller_tmp") || caller_tmp=
    case "$caller_tmp" in
        ''|/tmp|/tmp/*|/var/tmp|/var/tmp/*|/dev/shm|/dev/shm/*) caller_tmp=$(project_tmp "$root") ;;
    esac
    # Use the caller's writable temporary root, not the build disk's shared
    # scratch, which a read-only verifier may not let us write.
    # The suites assert a scratch outside every checkout: the caller's TMPDIR when it is
    # outside Git, otherwise the user's cache (never the system /tmp).
    test_tmp=$(outside_git_scratch ct "$caller_tmp")
    trap 'rm -rf --one-file-system -- "$test_tmp"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    export TMPDIR="$test_tmp"
fi
command -v cargo >/dev/null 2>&1 || PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
target="${CARGO_TARGET_DIR:-$root/target}"
if [ -n "$test_tmp" ]; then
    # Keep the bootstrap executable private too; leave the caller's target
    # unchanged for the existing build-to-UI handoff across separate commands.
    CARGO_BUILD_BUILD_DIR="${CARGO_BUILD_BUILD_DIR:-$target}" CARGO_TARGET_DIR="$test_tmp/runner" \
        "$HOME/.cargo/bin/cargo" build --locked --offline --quiet --manifest-path "$root/Cargo.toml" -p cortex-xtask
    xtask_bin="$test_tmp/runner/debug/cortex-xtask"
else
    "$HOME/.cargo/bin/cargo" build --locked --offline --quiet --manifest-path "$root/Cargo.toml" -p cortex-xtask
    xtask_bin="$target/debug/cortex-xtask"
fi
if [ "${1:-}" = clean-builds ] && [ -n "$build_storage_mount" ]; then
    # The package store and the checkout publication tree have separate retention
    # roots. Reconcile both so a direct hygiene invocation cannot leave the HDD
    # catalogue growing behind the checkout copies.
    shift
    for arg do
        case "$arg" in
            --root|--root=*|--output-root|--output-root=*) exec "$xtask_bin" clean-builds "$@" ;;
        esac
    done
    "$xtask_bin" clean-builds --output-root "$build_output" "$@"
    exec "$xtask_bin" clean-builds --output-root "$root/.workspace-build" "$@"
fi
if [ "${1:-}" = build-deb ] && [ -n "$build_storage_mount" ]; then
    case " $* " in *" --output-root "*) ;; *) set -- "$@" --output-root "$build_output" ;; esac
    reserve_package_space
fi
if [ -n "$test_tmp" ]; then
    "$xtask_bin" "$@"
    exit $?
fi
exec "$xtask_bin" "$@"

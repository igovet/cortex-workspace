#!/usr/bin/env bash
# Exercise mount selection without creating a shared cache or starting Cargo.
set -Eeuo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
. "$root/scripts/project-tmp.sh"
run=$(project_scratch "$root" command-test)
trap 'rm -rf -- "$run"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export TMPDIR="$run" TEMP="$run" TMP="$run"
export CARGO_TARGET_DIR="$run/target" CARGO_BUILD_BUILD_DIR="$run/target"
export CORTEX_BUILD_MOUNT="$run/missing-mount"
wrapper="$root/scripts/with-build-storage.sh"
cat > "$run/cargo" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $1 == test && $TMPDIR == "${0%/*}" && -z $CORTEX_BUILD_MOUNT ]]
[[ $CARGO_TARGET_DIR == "$TMPDIR/target" && $CARGO_BUILD_BUILD_DIR == "$TMPDIR/target" ]]
[[ $RUST_MIN_STACK == "$2" ]]
SH
chmod 700 "$run/cargo"
env -u RUST_MIN_STACK "$wrapper" "$run/cargo" test 16777216
RUST_MIN_STACK=8388608 "$wrapper" "$run/cargo" test 8388608

# Normal and isolated builds must still validate the configured mount.
expect_mount_check() {
    if "$@" 2>"$run/error"; then
        echo "Expected the missing build mount to be refused" >&2
        exit 1
    fi
    grep -Fq 'Expected build filesystem is not mounted' "$run/error"
}
expect_mount_check "$wrapper" --worktree true
expect_mount_check env -u CARGO_TARGET_DIR "$wrapper" true
expect_mount_check env CARGO_BUILD_BUILD_DIR="$run/other" "$wrapper" true

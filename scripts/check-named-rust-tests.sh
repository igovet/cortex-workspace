#!/usr/bin/env bash
# Run one exact native owner-controls library test and reject an empty Cargo pass.
set -euo pipefail
umask 022
export LC_ALL=C
if [[ $# != 1 || ! $1 =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]]; then
    echo "Usage: $0 TEST_NAME (in native_owner_controls::tests)" >&2
    exit 2
fi
name="native_owner_controls::tests::$1"
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$root"

# Only inherit a supervisor-owned private target. An arbitrary shared override
# can make even an exact filter execute stale code from another checkout.
if [[ ${TMPDIR:-} != "$root"/.tmp/command-* ||
      ${CARGO_TARGET_DIR:-} != "$TMPDIR/target" || ${CARGO_BUILD_BUILD_DIR:-} != "$TMPDIR/target" ]]; then
    unset CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR
fi

deadline=
for candidate in timeout gnutimeout; do
    if [[ $("$candidate" --version 2>/dev/null) == *"GNU coreutils"* ]]; then
        deadline=$candidate
        break
    fi
done
[[ -n $deadline ]] || { echo "GNU timeout is required." >&2; exit 2; }

. "$root/scripts/project-tmp.sh"
scratch=
if [[ ${TMPDIR:-} == /* ]]; then scratch=$(realpath -e -- "$TMPDIR") || scratch=; fi
case "$scratch" in
    ''|/tmp|/tmp/*|/var/tmp|/var/tmp/*|/dev/shm|/dev/shm/*) scratch=$(project_tmp "$root") ;;
esac
receipt=$(mktemp -- "$scratch/named-rust-test.XXXXXXXX")
trap 'rm -f -- "$receipt"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

"$deadline" --kill-after=5 1140 "$root/scripts/with-build-storage.sh" "$HOME/.cargo/bin/cargo" \
    test --locked --offline --color never -p workspace-service --lib -- \
    --exact "$name" --format pretty --color never | tee "$receipt"
if ! awk -v name="$name" '
    $0 == "running 1 test" { runs++ }
    $0 == "test " name " ... ok" { matches++ }
    /^test result:/ { summaries++ }
    /^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;/ { passed++ }
    END { exit !(runs == 1 && matches == 1 && summaries == 1 && passed == 1) }
' "$receipt"; then
    echo "Expected exactly one passing test: $name" >&2
    exit 1
fi

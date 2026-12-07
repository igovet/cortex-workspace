#!/bin/sh
# Runtime-provided baseline assertion for a test-first plan node.
#
# A test-first baseline node shows a regression failing BEFORE the source fix. A raw
# nonzero test run cannot be that node's passed check, so this helper runs the inner
# command, keeps its complete output, and exits 0 only when the planned baseline holds:
# the inner command failed (with the exact expected exit status when one is given) AND
# its output contains every expected failure text. Cite this helper's own run as the
# baseline node's passed check.
#
#   expect-failure.sh [--exit STATUS] --match TEXT [--match TEXT]... -- COMMAND [ARGS...]
#
#   --exit STATUS   the exact nonzero exit status the inner command must return
#                   (default: any nonzero status)
#   --match TEXT    a fixed string the inner output must contain (at least one is
#                   required, so an unrelated failure never satisfies the baseline)
#
# Exit status: 0 the baseline condition is established; 1 it is not (the inner command
# passed, failed with another status, or its output lacks an expected text); 2 usage
# error. The inner output is printed first and is the retained evidence.
set -u

usage() {
  echo "usage: expect-failure.sh [--exit STATUS] --match TEXT [--match TEXT]... -- COMMAND [ARGS...]" >&2
  exit 2
}

expected_status=
matches=''
count=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --exit)
      [ "$#" -ge 2 ] || usage
      case "$2" in
        '' | *[!0-9]*) echo "expect-failure: --exit needs a number" >&2; usage ;;
      esac
      if [ "$2" -eq 0 ]; then
        echo "expect-failure: --exit 0 is not a failure" >&2
        usage
      fi
      expected_status=$2
      shift 2
      ;;
    --match)
      [ "$#" -ge 2 ] || usage
      [ -n "$2" ] || usage
      count=$((count + 1))
      eval "match_$count=\$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    *) usage ;;
  esac
done
[ "$#" -gt 0 ] || usage
if [ "$count" -eq 0 ]; then
  echo "expect-failure: name the expected failure with --match; an unspecified failure is not a baseline" >&2
  usage
fi

# Scratch stays inside the project: never the system /tmp. Commands the runtime launches
# always set TMPDIR. Without it the helper falls back to a private `.tmp` folder below the
# current directory, ignored locally through the repository's `info/exclude` (the same
# layout as scripts/project-tmp.sh). The fallback is inlined because the installed package
# ships this one script alone, so it must not source a sibling script.
scratch_root=${TMPDIR:-}
if [ -z "$scratch_root" ]; then
  scratch_root="$PWD/.tmp"
  if [ -L "$scratch_root" ] || { [ -e "$scratch_root" ] && [ ! -d "$scratch_root" ]; }; then
    echo "expect-failure: $scratch_root is not a plain directory" >&2
    exit 2
  fi
  [ -d "$scratch_root" ] || (umask 077; mkdir -- "$scratch_root") || exit 2
  chmod 700 -- "$scratch_root" || exit 2
  if git rev-parse --git-dir >/dev/null 2>&1 && ! git check-ignore -q -- .tmp/probe 2>/dev/null; then
    prefix=$(git rev-parse --show-prefix 2>/dev/null || :)
    exclude=$(git rev-parse --path-format=absolute --git-path info/exclude 2>/dev/null || :)
    if [ -n "$exclude" ]; then
      mkdir -p -- "$(dirname -- "$exclude")" 2>/dev/null || :
      { [ ! -s "$exclude" ] || [ -z "$(tail -c1 "$exclude")" ] || echo; \
        echo '# Cortex: private scratch directory of the orchestration runtime'; \
        echo "/${prefix}.tmp/"; } >>"$exclude" 2>/dev/null || :
    fi
  fi
fi
mkdir -p "$scratch_root" || exit 2
output=$(mktemp "$scratch_root/expect-failure.XXXXXX") || exit 2
trap 'rm -f "$output"' EXIT HUP INT TERM

"$@" >"$output" 2>&1
status=$?
cat "$output"

if [ "$status" -eq 0 ]; then
  echo "expect-failure: baseline NOT established: the command passed (exit 0) but was expected to fail" >&2
  exit 1
fi
if [ -n "$expected_status" ] && [ "$status" -ne "$expected_status" ]; then
  echo "expect-failure: baseline NOT established: the command exited $status, expected $expected_status" >&2
  exit 1
fi
index=1
while [ "$index" -le "$count" ]; do
  eval "text=\$match_$index"
  if ! grep -F -q -- "$text" "$output"; then
    echo "expect-failure: baseline NOT established: the output does not contain the expected text: $text" >&2
    exit 1
  fi
  index=$((index + 1))
done
echo "expect-failure: baseline established: the command failed with exit $status and its output contains all $count expected text(s)"
exit 0

#!/usr/bin/env bash
# No process discovery or PID-based signaling, even during assertion cleanup.
set -Eeuo pipefail
umask 022
scripts=$(cd -- "$(dirname -- "$0")" && pwd -P)
. "$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)/project-tmp.sh"
scratch=$(outside_git_scratch otp)
. "$scripts/owned-test-process.sh"
cleanup() {
  stop_owned_test first || :
  stop_owned_test second || :
  rm -rf -- "$scratch"
}
trap cleanup EXIT
cc -std=c11 -O2 -Wall -Wextra -Werror "$scripts/owned-test-process.c" -o "$scratch/owned-test-process"
cat > "$scratch/identical-helper" <<'HELPER'
#!/usr/bin/env bash
trap 'echo stopped > "$1.term"; exit 0' TERM
if [[ $1 == */first ]]; then
  (trap 'echo stopped > "$1.descendant-term"; exit 0' TERM
   echo ready > "$1.descendant-ready"
   while :; do sleep .05; done) &
fi
echo "$$" > "$1.pid"
while [[ ! -e $1.finish ]]; do sleep .05; done
HELPER
chmod +x "$scratch/identical-helper"
for slot in first second; do
  start_owned_test "$slot" "$scratch/$slot.out" "$scratch/$slot.err" "$scratch/identical-helper" "$scratch/$slot"
done
for ((i=0;i<100;i++)); do
  [[ -s $scratch/first.pid && -s $scratch/second.pid && -s $scratch/first.descendant-ready ]] && break
  sleep .02
done
[[ -s $scratch/first.pid && -s $scratch/second.pid && -s $scratch/first.descendant-ready ]]
# Even the exact PID of the second, identically named fixture is not a handle.
if stop_owned_test "$(cat "$scratch/second.pid")"; then exit 1; fi
stop_owned_test first
[[ -f $scratch/first.descendant-term && -f $scratch/first.term && ! -e $scratch/second.term ]]
if stop_owned_test first; then exit 1; fi
if start_owned_test first /dev/null /dev/null true; then exit 1; fi
touch "$scratch/second.finish"
wait "${owned_test_pid[second]}"
[[ ! -e $scratch/second.term ]]
echo 'Owned cleanup passed: identical helpers, rejected numeric PID and expired registration, independent normal exit.'

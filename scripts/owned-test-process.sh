# Source from the checkout harness after allocating its private scratch directory.
# Each slot owns one anonymous connection to one supervisor. A PID is never a
# stop capability. The launcher can wait for the supervisor as an ordinary job.
declare -A owned_test_fd=() owned_test_pid=() owned_test_used=()
start_owned_test() {
  local slot=$1 output=$2 errors=$3 fd
  shift 3
  [[ -z ${owned_test_used[$slot]+x} ]] || return 1
  owned_test_used[$slot]=1
  exec {fd}> >(exec "$scratch/owned-test-process" "$@" >"$output" 2>"$errors")
  owned_test_pid[$slot]=$!
  owned_test_fd[$slot]=$fd
}
stop_owned_test() {
  local slot=$1 fd
  [[ -n ${owned_test_fd[$slot]+x} ]] || return 1
  fd=${owned_test_fd[$slot]}
  # A completed supervisor may have closed its pipe already.
  (trap '' PIPE; printf x >&"$fd") 2>/dev/null || :
  exec {fd}>&-
  wait "${owned_test_pid[$slot]}" || :
  unset 'owned_test_fd[$slot]' 'owned_test_pid[$slot]'
}

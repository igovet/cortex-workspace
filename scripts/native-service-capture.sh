#!/usr/bin/env bash
# Capture the real desktop shell against one disposable, no-engine Dev service.
set -euo pipefail
umask 022
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
. "$root/scripts/project-tmp.sh"

if [[ ${1:-} == --driver ]]; then
  shift
  binary=$1 stage=$2 profile=$3 question=$4 result=$5
  specimen="$WEBDEV_SCRATCH/slice-specimen.json"
  if [[ -f $specimen ]]; then
    actual=$(jq -er '.profile' "$specimen")
    [[ $profile == "$actual" ]] || { echo "Unexpected seed profile: $actual" >&2; exit 1; }
    [[ -n $question ]] || question=$(jq -er '.question.taskId' "$specimen")
    [[ -n $result ]] || result=$(jq -er '.done.taskId' "$specimen")
    cp -- "$specimen" "$stage/specimen.json"
  elif [[ $profile == slice ]]; then
    echo 'Slice seed did not produce slice-specimen.json' >&2
    exit 1
  fi
  for task in "$question" "$result"; do
    [[ $task =~ ^[a-zA-Z0-9._-]+$ && $task != . && $task != .. ]] || {
      echo 'Expected a question and result task ID (use --question-task and --result-task)' >&2
      exit 2
    }
  done
  [[ $question != "$result" ]] || { echo 'Question and result must be distinct tasks' >&2; exit 2; }
  binary_hash=$(sha256sum <"$binary")
  binary_hash=${binary_hash%% *}
  capture() {
    local screen=$1 state=$2 route=$3 size=$4 theme=$5 task=${6:-} file marker log ready_state
    case $state in
      phone-home) ready_state=PhoneHome ;;
      phone-question) ready_state=PhoneQuestion ;;
      *) ready_state=${state^} ;;
    esac
    local -a palette=()
    [[ $theme != light ]] || palette=(--light)
    file="$screen-$size-$theme.png"
    log="$WEBDEV_SCRATCH/capture.log"
    if ! timeout --foreground --kill-after=5 40 "$binary" \
        --service-socket "$WEBDEV_SOCKET" --data-dir "$WEBDEV_SCRATCH/client" \
        --open "$route" --size "$size" "${palette[@]}" \
        --service-capture "$state" "$stage/$file" >"$log" 2>&1; then
      printf 'Native capture failed: %s (%s)\n' "$file" "$route" >&2
      tail -n 25 "$log" >&2
      return 1
    fi
    if ! marker=$(grep '^NATIVE_SERVICE_READY ' "$log") ||
        [[ $marker != "NATIVE_SERVICE_READY $ready_state $route" || ! -s $stage/$file ]]; then
      printf 'Native capture did not produce the expected readiness marker and PNG: %s (%s)\n' "$file" "$route" >&2
      return 1
    fi
    jq -cn --arg screen "$screen" --arg file "$file" --arg route "$route" \
      --arg theme "$theme" --arg size "$size" --arg task "$task" --arg readiness "$marker" \
      '{screen:$screen,file:$file,route:$route,theme:$theme,size:$size,
        task_id:($task | select(length > 0) // null),readiness:$readiness}' \
      >>"$WEBDEV_SCRATCH/captures.ndjson"
    echo "Captured $file"
  }
  for theme in light dark; do
    for size in 960x540 1280x800 1920x1080; do
      capture conversation-question question "/m/local/t/$question" "$size" "$theme" "$question"
      capture conversation-result result "/m/local/t/$result" "$size" "$theme" "$result"
      capture board-columns board /m/local/board "$size" "$theme"
      capture settings-defaults settings /settings/machine/local/orchestration/defaults "$size" "$theme"
    done
    capture home-first-view phone-home /m/local 390x844 "$theme"
    capture conversation-phone phone-question "/m/local/t/$question" 390x844 "$theme" "$question"
  done
  [[ $(sha256sum <"$binary") == "$binary_hash  -" ]]
  jq -s --arg seed "$profile" --arg binary "$binary" --arg sha256 "$binary_hash" \
    --arg checkout "$root" --arg head "$(git -C "$root" rev-parse HEAD)" \
    --arg branch "$(git -C "$root" branch --show-current)" \
    --arg tracked_diff_sha256 "$(git -C "$root" diff --binary HEAD | sha256sum | cut -d' ' -f1)" \
    '{seed_profile:$seed,binary:{path:$binary,sha256:$sha256},
      checkout:{path:$checkout,head:$head,branch:$branch,tracked_diff_sha256:$tracked_diff_sha256},
      images:.}' "$WEBDEV_SCRATCH/captures.ndjson" >"$stage/manifest.json"
  (cd "$stage"; LC_ALL=C; files=(*.png manifest.json); [[ ! -f specimen.json ]] || files+=(specimen.json)
    sha256sum -- "${files[@]}" >SHA256SUMS)
  exit
fi

output="$root/.design-evidence/s05/service"
question=
result=
export WEBDEV_SEED_PROFILE="${WEBDEV_SEED_PROFILE:-slice}"
while (($#)); do
  case $1 in
    --output) output=${2:?Expected output directory}; shift 2 ;;
    --question-task) question=${2:?Expected task ID}; shift 2 ;;
    --result-task) result=${2:?Expected task ID}; shift 2 ;;
    --help)
      echo 'Usage: bash scripts/native-service-capture.sh [--output NEW_DIRECTORY] [--question-task ID --result-task ID]'
      echo 'Defaults to WEBDEV_SEED_PROFILE=slice and uses its specimen task IDs unless overridden.'
      exit 0 ;;
    *) echo "Unexpected argument: $1" >&2; exit 2 ;;
  esac
done
output=${output%/}
parent=$(realpath -e -- "$(dirname -- "$output")")
output="$parent/$(basename -- "$output")"
[[ -d $parent && ! -e $output && ! -L $output ]] || {
  echo "Output must be a new directory with an existing parent: $output" >&2
  exit 2
}
stage=$(project_scratch "$root" native-service-capture)
trap 'rm -rf --one-file-system -- "$stage"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
bash "$root/scripts/native-dev.sh" --xvfb -- --capture-driver \
  "$stage" "$WEBDEV_SEED_PROFILE" "$question" "$result"
mv -T --no-clobber -- "$stage" "$output"
[[ ! -e $stage ]] || { echo "Output already exists: $output" >&2; exit 1; }
printf 'Published native service capture: %s\n' "$output"

#!/usr/bin/env bash
# Compare TLC's complete reference relation with the inputs to the Rust tests.
set -euo pipefail
umask 022
export LC_ALL=C
specs=$(cd -- "$(dirname -- "$0")" && pwd -P)
models=(Lifecycle ReviewTransition RestartTransition ReceiptTransition)
pins() (
  cd "$specs"
  sha256sum check.sh
  for model in "${models[@]}"; do sha256sum "$model".{tla,cfg,tsv}; done
)
check_pins() {
  pins | diff -u "$specs/lifecycle.sha256" -
}
if [[ $# == 1 && $1 == --check-pins ]]; then
  check_pins
  exit
fi
root=$(cd "$specs/../../.." && pwd -P)
source "$root/scripts/project-tmp.sh"
write=false
if [[ ${1-} == --write ]]; then write=true; shift; fi
if (( $# == 0 )); then set -- "${models[@]}"; fi
for model in "$@"; do
  case $model in
    Lifecycle|ReviewTransition|RestartTransition|ReceiptTransition) ;;
    *) echo "Unknown model $model" >&2; exit 2 ;;
  esac
done
requested=("$@")
# A partial write may replace selected tables, but must never bless unrelated
# model or generator edits without reproducing all the other relations.
if $write; then set -- "${models[@]}"; fi
run=$(project_scratch "$root" tlc)
trap 'rm -r -- "$run"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export TMPDIR="$run" TEMP="$run" TMP="$run"
evidence=$(project_scratch "$root" tlc-evidence)
echo "TLC evidence $evidence"
cd "$run"
cp -- "$specs/check.sh" .
if [[ -n ${TLA2TOOLS_JAR-} ]]; then
  [[ $TLA2TOOLS_JAR == /* ]] || { echo "Use an absolute TLA2TOOLS_JAR path" >&2; exit 2; }
  cp -- "$TLA2TOOLS_JAR" tla2tools.jar
else
  curl -fsSL --max-time 30 -o tla2tools.jar \
    https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar
fi
echo '23fd7a13617b05a86f2ed3de0d86776968fa1f4096bbff2f5db98190728d091d  tla2tools.jar' | sha256sum -c -
sha256sum tla2tools.jar > "$evidence/sha256"
for model in "$@"; do
  cp "$specs/$model.tla" "$specs/$model.cfg" .
  log="$evidence/$model.log"
  timeout --kill-after=5 120 java -Djava.io.tmpdir="$run" -XX:+UseParallelGC -Xmx512m \
    -cp tla2tools.jar tlc2.TLC -workers 1 -config "$model.cfg" "$model.tla" > "$model.out" 2>&1 ||
    { cp "$model.out" "$log"; tail -50 "$log" >&2; exit 1; }
  # TLC wraps long tuples. Accept only flat records with unambiguous ASCII fields.
  awk -v logfile="$log" '
    /^<< *"REF",/ {
      while ($0 !~ />>$/) {
        if ((getline line) <= 0 || line !~ /^ +/ || length($0) > 4096) {
          print "Incomplete reference row", $0 > "/dev/stderr"; exit 1
        }
        $0 = $0 line
      }
      sub(/^<< */, "<<"); sub(/ *>>$/, ">>")
      if ($0 !~ /^<<"REF",( *("[a-zA-Z0-9_]+"|[0-9]+|TRUE|FALSE),)* *("[a-zA-Z0-9_]+"|[0-9]+|TRUE|FALSE)>>$/) {
        print "Malformed reference row", $0 > "/dev/stderr"; exit 1
      }
      sub(/^<<"REF", */, ""); sub(/>>$/, ""); gsub(/"/, ""); gsub(/, */, "\t")
      print; next
    }
    { print > logfile }
  ' "$model.out" | sort -u > "$model.tsv"
  grep -F 'Model checking completed. No error has been found.' "$log"
  grep -E '^[0-9]+ states generated, [0-9]+ distinct states found, 0 states left on queue\.$' "$log"
  test -s "$model.tsv" || { echo "Missing reference rows for $model" >&2; exit 1; }
  sha256sum "$model.tla" "$model.cfg" "$model.tsv" >> "$evidence/sha256"
  wc -l "$model.tsv"
  if ! $write || [[ " ${requested[*]} " != *" $model "* ]]; then
    diff -u "$specs/$model.tsv" "$model.tsv"
  fi
done
if $write; then
  for model in "${requested[@]}"; do cp -- "$model.tsv" "$specs/"; done
  # Hash the actual checked inputs and TLC outputs, then compare the checkout.
  (specs=$run; pins) > lifecycle.sha256
  pins | diff -u lifecycle.sha256 -
  cp -- lifecycle.sha256 "$specs/"
fi
check_pins

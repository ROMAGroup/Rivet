#!/usr/bin/env bash
# What `cargo test` runs, with several test programs at the same time.
# `cargo test` starts one after another, which leaves processors idle.
# Usage: scripts/test.sh [arguments for cargo test]. TEST_JOBS=<n> sets how
# many run at once (default: one per processor).
#
# Cargo builds the programs and calls this script to start each one (its
# "runner" setting), so folder, environment and arguments are Cargo's own.
# The script only notes the call, and starts what was noted when all is built.
# Doc tests come from a temporary folder of rustdoc's and run at once.
set -euo pipefail

# These hold how long something takes against a limit of a few seconds, so
# they run one at a time and before the others, as `cargo test` runs them. With
# four programs at once on four processors, review2_pr9_extract missed its limit.
alone='survival intake review_pr10_defects review2_pr9_extract review_pr9_extract_robustness'

if [ -n "${TEST_NOTES:-}" ]; then # called by Cargo, or by rustdoc
  case "$1" in */rustdoctest*) exec "$@" ;; esac
  name="$(basename "$1")"
  case " $alone " in *" ${name%-*} "*) when=alone ;; *) when=together ;; esac
  note="$TEST_NOTES/$when-$(printf %04d "$(find "$TEST_NOTES" -name '*.sh' | wc -l)").sh"
  runner="$TEST_RUNNER_SETTING"
  unset TEST_NOTES TEST_RUNNER_SETTING "$runner"
  # (Not `export -p`: it leaves out names like CARGO_BIN_EXE_my-program.)
  env -0 >"$note.env"
  { printf 'cd %q\nmapfile -d "" -t set <%q\nexec env -i "${set[@]}"' "$PWD" "$note.env"; printf ' %q' "$@"; echo; } >"$note"
  exit
fi

notes="$(mktemp -d)"
trap 'rm -rf "$notes"' EXIT
host="$(rustc -vV | sed -n 's/^host: //p')"
runner="CARGO_TARGET_$(tr 'a-z-' 'A-Z_' <<<"$host")_RUNNER"
self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
env CARGO_TERM_COLOR=never TEST_NOTES="$notes" TEST_RUNNER_SETTING="$runner" "$runner=bash $self" cargo test "$@" 2>&1 | tee "$notes/build.log"

# One program: its output in one piece, and a mark only if it said and
# returned that all of its tests passed.
one() {
  local status=0 began=$SECONDS
  bash "$1" >"$1.out" 2>&1 </dev/null || status=$?
  if [ "$status" = 0 ] && grep -q '^test result: ok\.' "$1.out"; then
    touch "$1.ok"
  fi
  { echo "== $(tail -n 1 "$1" | sed 's/^exec env -i "${set\[@\]}" //') ($((SECONDS - began)) s, exit $status)"; cat "$1.out"; } >"$1.said"
  cat "$1.said"
}
export -f one
find "$notes" -name 'alone-*.sh' | sort | xargs -P 1 -I{} bash -c 'one {}'
find "$notes" -name 'together-*.sh' | sort | xargs -P "${TEST_JOBS:-$(nproc)}" -I{} bash -c 'one {}'

started="$(grep -cE '^ +Running ' "$notes/build.log" || true)"
noted="$(find "$notes" -name '*.sh' | wc -l)"
passed="$(find "$notes" -name '*.ok' | wc -l)"
tests="$(find "$notes" -name '*.out' -exec cat {} + | sed -n 's/^test result: .* \([0-9]*\) passed; .*/\1/p' | awk '{ n += $1 } END { print n + 0 }')"
echo "$passed of $noted test programs passed, $tests tests"
if [ "$noted" = 0 ] || [ "$noted" != "$started" ] || [ "$noted" != "$passed" ]; then
  echo "Cargo named $started test programs, $noted were started. Not passed:" >&2
  for note in "$notes"/*.sh; do
    [ -e "$note.ok" ] || tail -n 1 "$note" | sed 's/^exec env -i "${set\[@\]}" /  /' >&2
  done
  exit 1
fi

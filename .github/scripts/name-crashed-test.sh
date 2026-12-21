#!/usr/bin/env bash
# Run a `cargo test ...` command and, when a test binary stops without a
# `test result:` line (SIGSEGV, abort, process::exit, OOM kill), name the tests
# that were running (#1422). The exit status is the command's own.
#
# libtest (stable) prints no line when a test starts if tests run in parallel,
# only when it ends. But it starts tests in the order `--list` prints them, so
# at the stop the running tests are the first unfinished ones in that order,
# at most one per test thread. The script lists those: no rerun, no extra run
# time on a green job. It is a short list of candidates, not one name, when
# tests run in parallel.
set -uo pipefail

if (($# == 0)); then
  echo "usage: $0 <command...>" >&2
  exit 2
fi

log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$@" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}

# Cargo prints `Running <target> (<binary>)` to stderr before each test binary
# and the binary prints `test result:` when it ends normally. A `Running` with
# no `test result:` before the next `Running` (or the end) is a binary that
# stopped. Colours are on in CI, so strip them first.
mapfile -t crashed < <(
  sed -E 's/\x1b\[[0-9;]*m//g' "$log" | awk '
    function flush() { if (bin != "" && !done) print bin }
    /^[[:space:]]*Running .*\(.*\)[[:space:]]*$/ {
      flush(); done = 0
      bin = $0; sub(/^.*\(/, "", bin); sub(/\)[[:space:]]*$/, "", bin)
      next
    }
    /^[[:space:]]*Doc-tests / { flush(); bin = ""; next }
    /^test result:/ { done = 1 }
    END { flush() }
  '
)

for bin in "${crashed[@]}"; do
  threads=${RUST_TEST_THREADS:-$(nproc)}
  echo
  echo "::error::test binary $bin stopped without a 'test result:' line (exit status $status)"
  if [[ ! -x "$bin" ]]; then
    echo "cannot list the tests: $bin is not an executable here"
    continue
  fi
  # Tests this binary reported as finished (plus its ignored tests), from the part of the log after its
  # Running line. Names are unique within a binary.
  finished=$(mktemp)
  sed -E 's/\x1b\[[0-9;]*m//g' "$log" |
    awk -v bin="$bin" '
      /^[[:space:]]*Running / { on = (index($0, "(" bin ")") > 0); next }
      on && /^test .* \.\.\. / { s = $0; sub(/^test /, "", s); sub(/ \.\.\. .*$/, "", s); print s }
    ' >"$finished"
  # Ignored tests are listed but never started; leave them out.
  "$bin" --list --ignored 2>/dev/null | sed -n 's/: test$//p' >>"$finished"
  echo "Tests running when $bin stopped (up to $threads at a time; started in list order, none of these reported a result):"
  "$bin" --list 2>/dev/null | sed -n 's/: test$//p' |
    grep -vxFf "$finished" | head -n "$threads" | sed 's/^/  /'
  rm -f "$finished"
done

exit "$status"

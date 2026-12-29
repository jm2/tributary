#!/usr/bin/env bash
# Repeat one `cargo test` invocation to measure an intermittent failure.
#
# Usage: scripts/probe-flaky-test.sh REPEAT OUTPUT_DIR CARGO_TEST_ARGS...
#
# Runs `cargo test CARGO_TEST_ARGS...` REPEAT times, each with its own
# GST_DEBUG_DUMP_DOT_DIR under OUTPUT_DIR. A failing run keeps its log and any
# GStreamer pipeline graphs there; a passing run leaves nothing behind. Exits
# non-zero if any run failed. Used by .github/workflows/flaky-test-probe.yml.
# Keep it compatible with macOS's /bin/bash 3.2.
set -uo pipefail

if [ "$#" -lt 2 ]; then
  echo "usage: $0 REPEAT OUTPUT_DIR CARGO_TEST_ARGS..." >&2
  exit 2
fi
repeat="$1"
output="$2"
shift 2
case "$repeat" in
  '' | *[!0-9]*)
    echo "REPEAT must be a whole number, got '${repeat}'" >&2
    exit 2
    ;;
esac
if [ "$repeat" -lt 1 ] || [ "$repeat" -gt 100 ]; then
  echo "REPEAT must be between 1 and 100, got ${repeat}" >&2
  exit 2
fi

mkdir -p "$output" || exit 2
# GStreamer reads GST_DEBUG_DUMP_DOT_DIR in every test process, whatever its
# working directory, so pass an absolute path. Under MSYS2 that must be the
# Windows form, which native programs understand.
if command -v cygpath >/dev/null 2>&1; then
  output="$(cygpath -am "$output")"
else
  output="$(cd "$output" && pwd -P)"
fi

failed=0
run=1
while [ "$run" -le "$repeat" ]; do
  graphs="${output}/run-${run}-graphs"
  log="${output}/run-${run}.log"
  mkdir -p "$graphs"
  started="$SECONDS"
  if GST_DEBUG_DUMP_DOT_DIR="$graphs" cargo test "$@" >"$log" 2>&1; then
    echo "run ${run}/${repeat}: passed in $((SECONDS - started))s"
    rm -f "$log"
  else
    failed=$((failed + 1))
    echo "run ${run}/${repeat}: FAILED in $((SECONDS - started))s; kept run-${run}.log"
    grep -E '^test .* FAILED$|panicked at' "$log" || true
  fi
  # Remove the graph directory unless a failing test wrote into it.
  rmdir "$graphs" 2>/dev/null || true
  run=$((run + 1))
done

summary="${failed} of ${repeat} runs failed: cargo test $*"
echo "$summary"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  echo "$summary" >>"$GITHUB_STEP_SUMMARY"
fi
[ "$failed" -eq 0 ]

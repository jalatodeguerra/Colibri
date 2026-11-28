#!/usr/bin/env bash
# Runs a test command (`cargo test ...`) and, when it fails, prints what failed once more at the
# very end of the output. GitHub keeps only the last 5000 lines of a job log, and a workspace
# test run prints more than that, so a failure in the middle would otherwise be cut off.
# The normal output is not touched: it goes through as it comes. The exit status is the
# command's. Usage: bash .github/scripts/ci-test.sh cargo test --workspace --no-fail-fast
set -u

dir="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
log="$(mktemp "$dir/ci-test-log.XXXXXX")"
trap 'rm -f "$log"' EXIT

"$@" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}

if [ "$status" -ne 0 ]; then
  # Colour codes would hide the words that are searched for.
  esc="$(printf '\033')"
  plain="$log.plain"
  sed "s/${esc}\[[0-9;]*m//g" "$log" >"$plain"
  echo
  echo "================ FAILURE SUMMARY: \`$*\` exited with status $status ================"
  echo "(the part of the log above that GitHub may have cut; the same lines are in the full output)"
  echo
  echo "---- build and harness errors ----"
  grep -E '^error(\[E[0-9]+\])?: |^error: test failed|^error: could not compile|^thread .* panicked at|^Caused by:' "$plain" | sort -u | head -n 100
  echo
  echo "---- what each failing test binary printed (the last 200 lines of each) ----"
  awk '
    function flush(   i, from) {
      if (n == 0) return
      print ""; print running
      from = n > 200 ? n - 199 : 1
      if (from > 1) print "... (" (from - 1) " earlier lines left out)"
      for (i = from; i <= n; i++) print buf[i]
      n = 0
    }
    /^ +Running / || /^ +Doc-tests / { running = $0 }
    /^failures:$/ && !inside { inside = 1; n = 0 }
    inside { buf[++n] = $0 }
    /^test result:/ { if (inside) flush(); inside = 0 }
  ' "$plain"
  echo
  echo "---- the tests that failed ----"
  grep -E '^test .* \.\.\. FAILED$|^test .* - should panic ... FAILED$' "$plain" | sort -u
  echo
  echo "---- results of the binaries that failed ----"
  grep -E '^test result: FAILED' "$plain"
  echo "================ end of the failure summary ================"
  rm -f "$plain"
fi
exit "$status"

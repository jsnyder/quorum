#!/bin/bash
# Five-model recall run over cases.json. Spends money (live, uncached reviews).
# Claude runs at lower parallelism with a longer total timeout: at --jobs 3 the
# first run lost 8-12% of axis calls (opus: instant failures under load; fable:
# the 300 s QUORUM_HTTP_TIMEOUT total cap).
#
# Exits 3 when any model's run errored (run_cases.py exits 3 when a case
# errored, #761) or crashed: such a run is not a result to compare.
# Each run's exit status goes to $OUT/<model>.rc (bash 3.2: no assoc arrays).
set -euo pipefail
cd "$(dirname "$0")"
Q=${QUORUM_BIN:-../../target/release/quorum}
OUT=${OUT:-out}
mkdir -p "$OUT"
FAST="gpt-5.6 gpt-6.1-sol gpt-6.1-terra"
SLOW="claude-opus-5-5 claude-fable-5-2"

run() { # model jobs: run one model, record its exit status, never abort the script
  local m=$1 jobs=$2 rc=0
  # A redirect that cannot be opened fails the command (rc 1) without
  # running it, and may leave no .err; the report below handles both.
  python3 run_cases.py cases.json --model "$m" --quorum "$Q" --jobs "$jobs" \
    > "$OUT/$m.json" 2> "$OUT/$m.err" || rc=$?
  echo "$rc" > "$OUT/$m.rc" || true  # unwritable: reported as "missing"
}

# Outputs from an earlier run must not stand in for this one's: a stale
# .rc of 0 would hide a run that crashed before writing its own.
for m in $FAST $SLOW; do rm -f "$OUT/$m.rc" "$OUT/$m.json" "$OUT/$m.err" 2>/dev/null || true; done

for m in $FAST; do run "$m" 4 & done
wait  # statuses are in the .rc files, not in wait's
for m in $SLOW; do
  QUORUM_HTTP_TIMEOUT=900 QUORUM_HTTP_READ_TIMEOUT=600 run "$m" 1
done

failed=0
for m in $FAST $SLOW; do
  rc=$(cat "$OUT/$m.rc" 2>/dev/null || echo missing)
  err="$OUT/$m.err"
  if [ ! -f "$err" ]; then
    # Not even the error log could be created (an unwritable $OUT).
    echo "CRASHED: $m (exit $rc); no error log at $err"
  elif grep -qF 'defects position-matched' -- "$err"; then
    # The whole summary: the score line, then any errored cases and the ERROR line.
    sed -n '/defects position-matched/,$p' "$err"
  else
    # No summary: the run crashed. Show how it ended.
    echo "CRASHED: $m (exit $rc); last lines of $err:"
    tail -n 20 "$err" || true
  fi
  [ "$rc" = 0 ] || failed=1
done
if [ "$failed" -ne 0 ]; then
  echo "ERROR: at least one model's run errored or crashed; see above." >&2
  exit 3
fi

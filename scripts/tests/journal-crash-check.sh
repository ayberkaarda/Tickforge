#!/usr/bin/env bash
# scripts/journal-crash.sh against fake `docker` and `curl`: the journal's
# written sequence must grow while the bots trade, and recovery after the
# kill must reach the value read just before it (less
# CRASH_LOSS_BOUND), from a recovery line of this restart, and the engine must
# then move past it.
#
#   bash scripts/tests/journal-crash-check.sh
set -euo pipefail
# The defaults are under test: nothing the caller set may leak in.
unset CRASH_LOSS_BOUND GATEWAY_URL

root="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# `kill` marks the crash. `logs` prints an old recovery line (from an earlier
# start, at FAKE_OLD) unless asked for a window that starts at the kill, then
# this restart's line (if FAKE_RECOVERED is set).
cat >"$tmp/bin/docker" <<'FAKE'
#!/usr/bin/env bash
line() { echo "gateway-1  | {\"fields\":{\"message\":\"engine recovered from the journal\",\"last_seq\":$1},\"target\":\"gateway\"}"; }
case " $* " in
  *" kill "*) touch "$FAKE_DIR/killed" ;;
  *" logs "*)
    [[ " $* " == *" --since 20"* ]] || line "$FAKE_OLD"
    [[ -n "$FAKE_RECOVERED" ]] && line "$FAKE_RECOVERED"
    ;;
esac
exit 0
FAKE
# /stats reports the journal at FAKE_WRITTEN less FAKE_GROWTH (default 1) on
# its first FAKE_STALE_READS reads (default 1) and at FAKE_WRITTEN after that;
# /book is at FAKE_AFTER once the gateway was killed and restarted, after
# failing FAKE_BOOK_FAILS times.
cat >"$tmp/bin/curl" <<'FAKE'
#!/usr/bin/env bash
if [[ "${*: -1}" == */stats && "$FAKE_WRITTEN" =~ ^[0-9]+$ ]]; then
  n="$(cat "$FAKE_DIR/stats-reads" 2>/dev/null || echo 0)"
  echo $((n + 1)) >"$FAKE_DIR/stats-reads"
fi
if [[ "${*: -1}" == */stats && "$FAKE_WRITTEN" =~ ^[0-9]+$ ]] && ((n < ${FAKE_STALE_READS:-1})); then
  FAKE_WRITTEN=$((FAKE_WRITTEN - ${FAKE_GROWTH:-1}))
  ((FAKE_WRITTEN >= 0)) || FAKE_WRITTEN=0
fi
if [[ "${*: -1}" == */book* && -e "$FAKE_DIR/killed" ]]; then
  n="$(cat "$FAKE_DIR/book-calls" 2>/dev/null || echo 0)"
  echo $((n + 1)) >"$FAKE_DIR/book-calls"
  if ((n < ${FAKE_BOOK_FAILS:-0})); then
    echo "curl: (7) Failed to connect" >&2
    exit 7
  fi
fi
case "${*: -1}" in
  */stats) echo "{\"commands_total\":9,\"engine_seq\":$FAKE_WRITTEN${FAKE_NO_JOURNAL:+0},\"journal_written_seq\":$FAKE_WRITTEN}" | sed "${FAKE_NO_JOURNAL:+s/,\"journal_written_seq\":[0-9]*//}" ;;
  *) echo "{\"seq\":1,\"engine_seq\":$FAKE_AFTER,\"bids\":[],\"asks\":[]}" ;;
esac
FAKE
printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/bin/sleep"
chmod +x "$tmp/bin/"*

fails=0

# Runs the crash check: written before the kill, recovered by this restart,
# engine sequence after it. Prints the exit status.
scenario() {
  local written="$1" recovered="$2" after="$3" status=0
  rm -f "$tmp/killed" "$tmp/book-calls" "$tmp/stats-reads"
  PATH="$tmp/bin:$PATH" FAKE_DIR="$tmp" FAKE_WRITTEN="$written" FAKE_RECOVERED="$recovered" \
    FAKE_AFTER="$after" FAKE_OLD="${FAKE_OLD:-999999}" \
    bash "$root/scripts/journal-crash.sh" >"$tmp/out.log" 2>&1 || status=$?
  echo "$status"
}

check() {
  local name="$1"
  shift
  if "$@"; then
    echo "ok: $name"
  else
    echo "FAIL: $name" >&2
    sed 's/^/    /' "$tmp/out.log" >&2
    fails=$((fails + 1))
  fi
}

not_killed() { [[ ! -e "$tmp/killed" ]]; }

check "rejectsRecoveryBelowWrittenCheckpoint" test "$(scenario 100 40 41)" -ne 0
check "rejectsLargeLossInRealisticRun" test "$(scenario 50000 1 2)" -ne 0
check "acceptsFullRecovery" test "$(scenario 50000 50000 50001)" -eq 0
check "acceptsLossWithinConfiguredBound" test "$(CRASH_LOSS_BOUND=16 scenario 100 90 101)" -eq 0
check "rejectsLossBeyondConfiguredBound" test "$(CRASH_LOSS_BOUND=16 scenario 100 80 101)" -ne 0
check "rejectsNoJournalProgressBeforeTheCrash" test "$(scenario 0 40 41)" -ne 0
check "rejectsWrittenSeqThatDoesNotMoveBeforeTheKill" test "$(FAKE_GROWTH=0 scenario 100 100 101)" -ne 0
check "  ...and did not kill the gateway" not_killed
check "acceptsWrittenSeqThatGrowsAfterAnIdleMoment" test "$(FAKE_STALE_READS=6 scenario 100 100 101)" -eq 0
check "rejectsGatewayWithoutJournalProgress" test "$(FAKE_NO_JOURNAL=1 scenario 100 100 101)" -ne 0
check "ignoresRecoveryLineFromAnEarlierStart" test "$(FAKE_OLD=100 scenario 100 '' 101)" -ne 0
check "rejectsEngineThatDoesNotMoveOn" test "$(scenario 100 100 100)" -ne 0
check "retriesAfterATransientBookFailure" test "$(FAKE_BOOK_FAILS=2 scenario 100 100 101)" -eq 0
check "rejectsNonIntegerWrittenSeq" test "$(scenario 1e5 1 2)" -ne 0
check "rejectsLeadingZeroRecoveredSeq" test "$(scenario 100 0100 101)" -ne 0
check "rejectsNonIntegerEngineSeq" test "$(scenario 100 100 1e9)" -ne 0
for bad in '1+1' '-5' 'x' '' '99999999999999999999' 'a[$(touch "$FAKE_DIR/pwned")]'; do
  check "rejectsLossBound '$bad' before the kill" test "$(CRASH_LOSS_BOUND="$bad" scenario 100 100 101)" -ne 0
  check "  ...and did not kill the gateway" not_killed
done
check "neverEvaluatesTheLossBound" test ! -e "$tmp/pwned"

if ((fails)); then
  echo "journal-crash-check: $fails check(s) failed" >&2
  exit 1
fi
echo "journal-crash-check: all checks passed"

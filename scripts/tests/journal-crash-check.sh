#!/usr/bin/env bash
# scripts/journal-crash.sh against fake `docker` and `curl`: recovery must
# reach the engine sequence seen before the kill, less the most a crash can
# lose (ADR 0005), and the engine must then move past it.
#
#   bash scripts/tests/journal-crash-check.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# `docker compose ... kill` marks the crash; `logs` prints the recovery line.
cat >"$tmp/bin/docker" <<'FAKE'
#!/usr/bin/env bash
case " $* " in
  *" kill "*) touch "$FAKE_DIR/killed" ;;
  *" logs "*) echo "gateway-1  | {\"fields\":{\"message\":\"engine recovered from the journal\",\"last_seq\":$FAKE_RECOVERED},\"target\":\"gateway\"}" ;;
esac
FAKE
# /book reports FAKE_BEFORE until the kill, FAKE_AFTER from then on.
cat >"$tmp/bin/curl" <<'FAKE'
#!/usr/bin/env bash
seq="$FAKE_BEFORE"
[[ -e "$FAKE_DIR/killed" ]] && seq="$FAKE_AFTER"
echo "{\"seq\":1,\"engine_seq\":$seq,\"bids\":[],\"asks\":[]}"
FAKE
printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/bin/sleep"
chmod +x "$tmp/bin/"*

fails=0

# Runs the crash check for one scenario; prints its exit status.
scenario() {
  local before="$1" recovered="$2" after="$3" status=0
  rm -f "$tmp/killed"
  PATH="$tmp/bin:$PATH" FAKE_DIR="$tmp" FAKE_BEFORE="$before" FAKE_RECOVERED="$recovered" FAKE_AFTER="$after" \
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

check "rejectsRecoveryBelowDurableCheckpoint" test "$(CRASH_LOSS_BOUND=0 scenario 100 40 41)" -ne 0
check "rejectsRecoveryBeyondTheCrashLossBound" test "$(scenario 200000 40 41)" -ne 0
check "acceptsLossWithinTheBound" test "$(CRASH_LOSS_BOUND=16 scenario 100 90 101)" -eq 0
check "acceptsFullRecovery" test "$(scenario 200000 200000 200001)" -eq 0
check "rejectsNoProgressBeforeTheCrash" test "$(scenario 0 40 41)" -ne 0
check "rejectsEngineThatDoesNotMoveOn" test "$(scenario 200000 200000 200000)" -ne 0

if ((fails)); then
  echo "journal-crash-check: $fails check(s) failed" >&2
  exit 1
fi
echo "journal-crash-check: all checks passed"

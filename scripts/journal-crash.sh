#!/usr/bin/env bash
# Crash test for the input journal (M1) against a running compose stack with
# bots: kill the gateway with SIGKILL (no shutdown, no final snapshot), start
# it again and check that it recovered the engine from the journal, up to the
# progress the engine had made before the kill.
set -euo pipefail

COMPOSE=(docker compose -f deploy/docker-compose.yml --profile demo)
GATEWAY_URL="${GATEWAY_URL:-http://localhost:8080}"
# The most acknowledged commands a crash of the process can lose (ADR 0005,
# `JournalConfig::max_lost_on_crash`): the journal ring (65 536 commands by
# default) plus one drained batch (4 096).
CRASH_LOSS_BOUND="${CRASH_LOSS_BOUND:-69632}"

# Engine sequence of the last market-data update, empty if the gateway did not answer.
engine_seq() {
  curl -fsS "$GATEWAY_URL/book?depth=1" | grep -o '"engine_seq":[0-9]*' | cut -d: -f2 || true
}

# Let the bots trade for a moment so the journal has something in it.
sleep 5
# Every command up to this one had been applied when it was read; the kill
# comes after it, so recovery must get at least this far, less what a crash
# may lose.
before="$(engine_seq)"
if [[ -z "$before" || "$before" -eq 0 ]]; then
  echo "FAIL: the engine made no progress before the crash (engine_seq '${before}')" >&2
  exit 1
fi
echo "ok: engine at command $before before the crash"
"${COMPOSE[@]}" kill -s SIGKILL gateway
"${COMPOSE[@]}" up -d --wait --wait-timeout 120 gateway

line="$("${COMPOSE[@]}" logs --no-color --since 2m gateway \
  | grep -o '{.*"engine recovered from the journal".*}' | tail -n 1 || true)"
if [[ -z "$line" ]]; then
  echo "FAIL: the restarted gateway did not report a journal recovery" >&2
  exit 1
fi
last_seq="$(grep -o '"last_seq":[0-9]*' <<<"$line" | head -n 1 | cut -d: -f2)"
if [[ -z "$last_seq" || "$last_seq" -eq 0 ]]; then
  echo "FAIL: recovery found no journaled commands: $line" >&2
  exit 1
fi
floor=$((before - CRASH_LOSS_BOUND))
if ((last_seq < floor)); then
  echo "FAIL: recovered only to command $last_seq; the engine was at $before before the crash and a crash loses at most $CRASH_LOSS_BOUND" >&2
  exit 1
fi
echo "ok: recovered from the journal at command $last_seq (at least $floor: $before before the crash, at most $CRASH_LOSS_BOUND lost)"
echo "    $line"

# The recovered engine continues the sequence: new market data carries
# engine sequence numbers above the recovered one.
for _ in $(seq 1 90); do
  seq_now="$(engine_seq)"
  if [[ -n "$seq_now" && "$seq_now" -gt "$last_seq" ]]; then
    echo "ok: engine sequence continues ($seq_now > $last_seq)"
    exit 0
  fi
  sleep 1
done
echo "FAIL: engine sequence did not move past $last_seq after the restart" >&2
exit 1

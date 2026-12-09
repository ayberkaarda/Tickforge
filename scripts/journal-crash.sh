#!/usr/bin/env bash
# Crash test for the input journal (M1) against a running compose stack with
# bots: kill the gateway with SIGKILL (no shutdown, no final snapshot), start
# it again and check that it recovered the engine from the journal, at least
# up to what the journal had written before the kill.
#
# The checkpoint is `/stats` `journal_written_seq`: commands the journal has
# handed to the operating system, which a crash of the process does not lose
# (ADR 0005). So by default no loss is allowed; CRASH_LOSS_BOUND (a decimal
# number of commands) tolerates some, for setups where the journal volume may
# lose writes the OS accepted. Commands not yet written when the process dies
# can be lost too, at most `JournalConfig::max_lost_on_crash`, but they come
# after the checkpoint and are not checked here.
set -euo pipefail

COMPOSE=(docker compose -f deploy/docker-compose.yml --profile demo)
GATEWAY_URL="${GATEWAY_URL:-http://localhost:8080}"
CRASH_LOSS_BOUND="${CRASH_LOSS_BOUND-0}"

# Checked before anything is killed, and only ever used as a plain decimal.
if [[ ! "$CRASH_LOSS_BOUND" =~ ^[0-9]{1,15}$ ]]; then
  echo "FAIL: CRASH_LOSS_BOUND must be a decimal number of commands, got '$CRASH_LOSS_BOUND'" >&2
  exit 1
fi
loss_bound=$((10#$CRASH_LOSS_BOUND))

# A field of a JSON body on stdin that is a plain non-negative integer (no
# sign, exponent, fraction or leading zero), empty otherwise or if absent.
field() {
  local v
  v="$(grep -o "\"$1\":[^,}]*" | head -n 1 | cut -d: -f2- | tr -d '[:space:]' || true)"
  if [[ "$v" =~ ^(0|[1-9][0-9]{0,17})$ ]]; then echo "$v"; fi
}

# GET a gateway URL; prints nothing if it fails, so callers can retry.
get() {
  curl -fsS "$GATEWAY_URL$1" 2>/dev/null || true
}

# Let the bots trade for a moment so the journal has something in it, and see
# it grow: a journal left over from an earlier run would hold a written
# sequence too, but one that this run's traffic does not move. The bots can
# pause for a moment, so growth gets up to 20 s before the journal counts as
# stale.
sleep 5
first="$(get /stats | field journal_written_seq)"
written="$first"
for _ in $(seq 1 20); do
  [[ -n "$first" ]] || break
  sleep 1
  written="$(get /stats | field journal_written_seq)"
  if [[ -z "$written" ]] || ((written > first)); then
    break
  fi
done
if [[ -z "$first" || -z "$written" ]]; then
  echo "FAIL: /stats reports no integer journal_written_seq; is the journal on?" >&2
  exit 1
fi
if ((written == 0)); then
  echo "FAIL: the journal had written nothing before the crash" >&2
  exit 1
fi
if ((written <= first)); then
  echo "FAIL: the journal's written sequence did not move from $first in 20 s; are the bots trading?" >&2
  exit 1
fi
echo "ok: journal written up to command $written before the crash"

# Only log lines from this restart count, not an earlier start's recovery.
since="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
"${COMPOSE[@]}" kill -s SIGKILL gateway
"${COMPOSE[@]}" up -d --wait --wait-timeout 120 gateway

line="$("${COMPOSE[@]}" logs --no-color --since "$since" gateway \
  | grep -o '{.*"engine recovered from the journal".*}' | tail -n 1 || true)"
if [[ -z "$line" ]]; then
  echo "FAIL: the restarted gateway did not report a journal recovery" >&2
  exit 1
fi
last_seq="$(field last_seq <<<"$line")"
if [[ -z "$last_seq" ]] || ((last_seq == 0)); then
  echo "FAIL: recovery found no journaled commands: $line" >&2
  exit 1
fi
floor=$((written - loss_bound))
if ((last_seq < floor)); then
  echo "FAIL: recovered only to command $last_seq; the journal had written $written before the crash (allowed loss $loss_bound)" >&2
  exit 1
fi
echo "ok: recovered from the journal at command $last_seq (written before the crash: $written, allowed loss $loss_bound)"
echo "    $line"

# The recovered engine continues the sequence: new market data carries
# engine sequence numbers above the recovered one.
for _ in $(seq 1 90); do
  # A failed read (the gateway still starting) is just another try.
  seq_now="$(get "/book?depth=1" | field engine_seq)"
  if [[ -n "$seq_now" ]] && ((seq_now > last_seq)); then
    echo "ok: engine sequence continues ($seq_now > $last_seq)"
    exit 0
  fi
  sleep 1
done
echo "FAIL: engine sequence did not move past $last_seq after the restart" >&2
exit 1

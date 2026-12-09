#!/usr/bin/env bash
# Smoke test against a running compose stack.
set -euo pipefail

GATEWAY_URL="${GATEWAY_URL:-http://localhost:8080}"
WEB_URL="${WEB_URL:-http://localhost:3000}"
RETRIES="${RETRIES:-30}"

wait_for() {
  local url="$1" i
  for ((i = 1; i <= RETRIES; i++)); do
    if curl -fsS "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "FAIL: $url did not respond after ${RETRIES}s" >&2
  return 1
}

# Succeeds when stdin is exactly one JSON object whose top-level `status` is
# the string "ok". The parser decides and answers with its exit status; JQ /
# NODE name the binaries (jq is used where installed, else node).
health_ok() {
  local jq="${JQ:-jq}" node="${NODE:-node}"
  if command -v "$jq" >/dev/null 2>&1; then
    "$jq" -e -s 'length == 1 and (.[0] | type == "object" and .status == "ok")' >/dev/null 2>&1
  elif command -v "$node" >/dev/null 2>&1; then
    "$node" -e '
      let s = "";
      process.stdin.on("data", (d) => (s += d)).on("end", () => {
        let v;
        try {
          v = JSON.parse(s);
        } catch {
          process.exit(1);
        }
        const ok = v !== null && typeof v === "object" && !Array.isArray(v) && v.status === "ok";
        process.exit(ok ? 0 : 1);
      });' 2>/dev/null
  else
    echo "FAIL: the health check needs jq or node to read JSON" >&2
    return 2
  fi
}

expect_ok_status() {
  local name="$1" url="$2" body status=0
  wait_for "$url"
  body="$(curl -fsS "$url")"
  printf '%s' "$body" | health_ok || status=$?
  if ((status == 2)); then
    return 1
  elif ((status != 0)); then
    echo "FAIL: $name health returned: $body" >&2
    return 1
  fi
  echo "ok: $name $url -> $body"
}

expect_ok_status gateway "$GATEWAY_URL/health"
expect_ok_status web "$WEB_URL/api/health"

wait_for "$WEB_URL/"
if ! curl -fsS "$WEB_URL/" | grep -q "Tickforge"; then
  echo "FAIL: web index page does not contain 'Tickforge'" >&2
  exit 1
fi
echo "ok: web $WEB_URL/ renders"

echo "smoke: all checks passed"

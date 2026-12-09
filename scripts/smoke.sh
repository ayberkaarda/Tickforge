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

# Top-level `status` of a JSON body on stdin, empty if it is not a JSON object
# (jq where installed, else node).
json_status() {
  if command -v jq >/dev/null 2>&1; then
    jq -r 'if type == "object" and (.status | type) == "string" then .status else empty end' 2>/dev/null || true
  else
    node -e '
      let s = "";
      process.stdin.on("data", (d) => (s += d)).on("end", () => {
        try {
          const v = JSON.parse(s);
          if (v && typeof v === "object" && typeof v.status === "string") console.log(v.status);
        } catch {}
      });' 2>/dev/null || true
  fi
}

expect_ok_status() {
  local name="$1" url="$2" body
  wait_for "$url"
  body="$(curl -fsS "$url")"
  if [[ "$(json_status <<<"$body")" != "ok" ]]; then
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

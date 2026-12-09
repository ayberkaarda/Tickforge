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

# The body goes to the parser through a file, byte for byte: a shell variable
# would drop a NUL byte and hand the parser a different body.
body_file="$(mktemp)"
trap 'rm -f "$body_file"' EXIT

expect_ok_status() {
  local name="$1" url="$2" body status=0
  wait_for "$url"
  curl -fsS "$url" >"$body_file"
  body="$(tr -d '\0' <"$body_file")"
  # No JSON text holds a raw NUL, and some jq versions stop reading at the
  # first one, so it is refused before any parser sees the body.
  if (($(wc -c <"$body_file") != $(tr -d '\0' <"$body_file" | wc -c))); then
    echo "FAIL: $name health body contains a NUL byte: $body" >&2
    return 1
  fi
  health_ok <"$body_file" || status=$?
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

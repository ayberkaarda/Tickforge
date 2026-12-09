#!/usr/bin/env bash
# scripts/smoke.sh against a fake `curl`: a health body passes only when its
# top-level `status` is "ok", not when "ok" appears anywhere in it.
#
#   bash scripts/tests/smoke-health.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# Health endpoints answer FAKE_HEALTH; the index page names the app.
cat >"$tmp/bin/curl" <<'FAKE'
#!/usr/bin/env bash
case "${*: -1}" in
  */health) printf '%s\n' "$FAKE_HEALTH" ;;
  *) echo "<html><title>Tickforge</title></html>" ;;
esac
FAKE
chmod +x "$tmp/bin/curl"

fails=0

# Runs the smoke test with every health endpoint answering $1; prints its exit status.
smoke() {
  local status=0
  PATH="$tmp/bin:$PATH" FAKE_HEALTH="$1" RETRIES=1 bash "$root/scripts/smoke.sh" >"$tmp/out.log" 2>&1 || status=$?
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

check "acceptsTopLevelOk" test "$(smoke '{"status":"ok"}')" -eq 0
check "acceptsTopLevelOkWithSpaces" test "$(smoke '{ "status" : "ok", "version": "1" }')" -eq 0
check "rejectsNestedOk" test "$(smoke '{"status":"degraded","components":{"engine":{"status":"ok"}}}')" -ne 0
check "rejectsDown" test "$(smoke '{"status":"down"}')" -ne 0
check "rejectsNonJson" test "$(smoke 'status: ok "status":"ok"')" -ne 0

if ((fails)); then
  echo "smoke-health: $fails check(s) failed" >&2
  exit 1
fi
echo "smoke-health: all checks passed"

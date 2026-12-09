#!/usr/bin/env bash
# scripts/smoke.sh against a fake `curl`: a health body passes only when it is
# one JSON object whose top-level `status` is exactly "ok". Both parsers smoke.sh
# can use (jq, node) are tested on their own; JQ / NODE name the binaries, and
# pointing one at a missing file takes it out.
#
#   bash scripts/tests/smoke-health.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# Health endpoints answer FAKE_HEALTH (printf escapes allowed); the index page names the app.
cat >"$tmp/bin/curl" <<'FAKE'
#!/usr/bin/env bash
case "${*: -1}" in
  */health) printf "$FAKE_HEALTH" ;;
  *) echo "<html><title>Tickforge</title></html>" ;;
esac
FAKE
chmod +x "$tmp/bin/curl"

fails=0
missing="$tmp/not-installed"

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

# The same cases through one parser, the other taken out.
cases() {
  local via="$1"
  check "$via acceptsTopLevelOk" test "$(smoke '{"status":"ok"}\n')" -eq 0
  check "$via acceptsTopLevelOkWithSpaces" test "$(smoke '{ "status" : "ok", "version": "1" }')" -eq 0
  check "$via rejectsNestedOk" test "$(smoke '{"status":"degraded","components":{"engine":{"status":"ok"}}}')" -ne 0
  check "$via rejectsDown" test "$(smoke '{"status":"down"}')" -ne 0
  check "$via rejectsNonJson" test "$(smoke 'status: ok "status":"ok"')" -ne 0
  check "$via rejectsTrailingContent" test "$(smoke '{"status":"ok"} {"status":"down"}')" -ne 0
  check "$via rejectsTrailingGarbage" test "$(smoke '{"status":"ok"} garbage')" -ne 0
  check "$via rejectsOkWithNewline" test "$(smoke '{"status":"ok\\n"}')" -ne 0
  check "$via rejectsArray" test "$(smoke '[{"status":"ok"}]')" -ne 0
  # A raw NUL byte (printf turns \0 into one) must reach the parser, which refuses it.
  check "$via rejectsRawNulInStatus" test "$(smoke '{"status":"o\0k"}')" -ne 0
  check "$via rejectsRawNulAfterTheObject" test "$(smoke '{"status":"ok"}\0garbage')" -ne 0
}

if command -v jq >/dev/null 2>&1; then
  NODE="$missing" cases jq
else
  echo "skip: jq not installed, its path is not tested here"
fi
if command -v node >/dev/null 2>&1; then
  JQ="$missing" cases node
else
  echo "skip: node not installed, its path is not tested here"
fi
# Some jq versions stop reading at the first NUL byte and would see only the
# object before it; smoke.sh refuses a body with a NUL before any parser runs.
# A parser that accepts everything shows it.
printf '#!/usr/bin/env bash\ncat >/dev/null\nexit 0\n' >"$tmp/bin/accept-all"
chmod +x "$tmp/bin/accept-all"
check "rejectsNulBeforeParsing" test "$(JQ="$tmp/bin/accept-all" smoke '{"status":"ok"}\0garbage')" -ne 0
JQ="$missing" NODE="$missing" check "failsClearlyWithoutAParser" test "$(JQ="$missing" NODE="$missing" smoke '{"status":"ok"}')" -ne 0
check "  ...and says why" grep -q "needs jq or node" "$tmp/out.log"

if ((fails)); then
  echo "smoke-health: $fails check(s) failed" >&2
  exit 1
fi
echo "smoke-health: all checks passed"

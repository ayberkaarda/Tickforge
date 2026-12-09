#!/usr/bin/env bash
# scripts/loadtest.sh must not replace a report unless every row was measured.
# The load harness is replaced by fakes (LOADTEST_BIN) and cargo by a no-op.
#
#   bash scripts/tests/loadtest-report.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/bin/cargo"
# Rejects the run like the real harness does for --commands 0.
printf '#!/usr/bin/env bash\necho "error: --commands must be positive" >&2\nexit 2\n' >"$tmp/bin/fail"
# One markdown row per run.
cat >"$tmp/bin/ok" <<'FAKE'
#!/usr/bin/env bash
echo "| fake | row | spin | 1 | 1 | 1 | 1 | 1 | 1 |"
FAKE
# Measures the baseline book, fails on the dense one.
cat >"$tmp/bin/half" <<'FAKE'
#!/usr/bin/env bash
case " $* " in *" dense "*) echo "error: dense failed" >&2; exit 1 ;; esac
echo "| baseline | row | spin | 1 | 1 | 1 | 1 | 1 | 1 |"
FAKE
chmod +x "$tmp/bin/"*

fails=0
previous="PREVIOUS GOOD REPORT"

# Runs the script with a fake harness; prints its exit status.
run() {
  local bin="$1" status=0
  printf '%s\n' "$previous" >"$tmp/results.md"
  PATH="$tmp/bin:$PATH" LOADTEST_BIN="$tmp/bin/$bin" COMMANDS="${COMMANDS:-10}" OUT="$tmp/results.md" \
    bash "$root/scripts/loadtest.sh" >"$tmp/out.log" 2>"$tmp/err.log" || status=$?
  echo "$status"
}

check() {
  local name="$1"
  shift
  if "$@"; then
    echo "ok: $name"
  else
    echo "FAIL: $name" >&2
    sed 's/^/    /' "$tmp/err.log" >&2
    fails=$((fails + 1))
  fi
}

status="$(COMMANDS=0 run fail)"
check "failedMeasurementExitsNonZero" test "$status" -ne 0
check "failedMeasurementPreservesReport" test "$(cat "$tmp/results.md")" = "$previous"

status="$(run half)"
check "partialMeasurementExitsNonZero" test "$status" -ne 0
check "partialMeasurementPreservesReport" test "$(cat "$tmp/results.md")" = "$previous"

printf '%s\n' "$previous" >"$tmp/results.md"
inode_before="$(ls -i "$tmp/results.md" | cut -d' ' -f1)"
status="$(run ok)"
check "fullMeasurementSucceeds" test "$status" -eq 0
check "fullMeasurementWritesSixRows" test "$(grep -c '^| fake |' "$tmp/results.md")" -eq 6
# The old report is never truncated in place: the new one is renamed over it.
check "replacesTheReportByRename" test "$(ls -i "$tmp/results.md" | cut -d' ' -f1)" != "$inode_before"
check "leavesNoTemporaryFile" test "$(find "$tmp" -maxdepth 1 -name 'results.md?*' | wc -l)" -eq 0

# A report kept private stays private, and a symlinked report is written
# through the link. Skipped where the file system cannot show either.
printf 'x\n' >"$tmp/probe" && chmod 600 "$tmp/probe"
if [[ "$(stat -c %a "$tmp/probe" 2>/dev/null)" == 600 ]]; then
  printf '%s\n' "$previous" >"$tmp/private.md"
  chmod 600 "$tmp/private.md"
  PATH="$tmp/bin:$PATH" LOADTEST_BIN="$tmp/bin/ok" COMMANDS=10 OUT="$tmp/private.md" \
    bash "$root/scripts/loadtest.sh" >"$tmp/out.log" 2>"$tmp/err.log" || true
  check "keepsTheReportMode" test "$(stat -c %a "$tmp/private.md")" = 600
  check "  ...and writes it" test "$(grep -c '^| fake |' "$tmp/private.md")" -eq 6
else
  echo "skip: file modes are not kept here"
fi
mkdir -p "$tmp/real"
printf '%s\n' "$previous" >"$tmp/real/report.md"
if ln -s "$tmp/real/report.md" "$tmp/link.md" 2>/dev/null && [[ -L "$tmp/link.md" ]]; then
  PATH="$tmp/bin:$PATH" LOADTEST_BIN="$tmp/bin/ok" COMMANDS=10 OUT="$tmp/link.md" \
    bash "$root/scripts/loadtest.sh" >"$tmp/out.log" 2>"$tmp/err.log" || true
  check "keepsTheSymlink" test -L "$tmp/link.md"
  check "  ...and writes its target" test "$(grep -c '^| fake |' "$tmp/real/report.md")" -eq 6
else
  echo "skip: symbolic links are not available here"
fi

if ((fails)); then
  echo "loadtest-report: $fails check(s) failed" >&2
  exit 1
fi
echo "loadtest-report: all checks passed"

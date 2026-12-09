#!/usr/bin/env bash
# Checks the published ports Compose renders from deploy/docker-compose.yml
# (`docker compose config`, no daemon needed):
#   - a public TICKFORGE_PUBLISH_IP does not expose the unauthenticated OTLP
#     receiver, which has its own TICKFORGE_OTLP_PUBLISH_IP;
#   - the web app gets the gateway's published port for the browser's
#     WebSocket URL and CSP.
#
#   bash scripts/tests/compose-config.sh
set -euo pipefail

cd "$(dirname "$0")/../.."

fails=0

# Compose also reads deploy/.env unless given another env file; an empty one
# keeps a local .env out of the rendered config.
empty_env="$(mktemp)"
trap 'rm -f "$empty_env"' EXIT

# Prints "<host_ip> <published>" for the first port of a service, then the
# service's GATEWAY_WS_PORT (or "-") on a second line.
render() {
  local service="$1"
  shift
  # Only the variables a case sets count, not the caller's environment or a
  # local deploy/.env.
  env -u TICKFORGE_PUBLISH_IP -u TICKFORGE_OTLP_PUBLISH_IP -u TICKFORGE_GATEWAY_PORT \
    -u TICKFORGE_WEB_PORT -u TICKFORGE_OTLP_PORT -u TICKFORGE_PUBLIC_WS "$@" \
    docker compose --env-file "$empty_env" -f deploy/docker-compose.yml \
      --profile observability config --format json \
    | node -e '
      let s = "";
      process.stdin.on("data", (d) => (s += d)).on("end", () => {
        const svc = JSON.parse(s).services[process.argv[1]];
        const p = (svc.ports || [])[0] || {};
        console.log(`${p.host_ip || "-"} ${p.published || "-"}`);
        console.log((svc.environment || {}).GATEWAY_WS_PORT || "-");
      });' "$service"
}

expect() {
  local name="$1" want="$2" got="$3"
  if [[ "$got" == "$want" ]]; then
    echo "ok: $name"
  else
    echo "FAIL: $name: want '$want', got '$got'" >&2
    fails=$((fails + 1))
  fi
}

out="$(render otel-collector TICKFORGE_PUBLISH_IP=0.0.0.0)"
expect "publicWebKeepsIngestPrivate" "127.0.0.1 4318" "$(head -n 1 <<<"$out")"
out="$(render otel-collector TICKFORGE_PUBLISH_IP=0.0.0.0 TICKFORGE_OTLP_PUBLISH_IP=0.0.0.0)"
expect "ingestPublishedOnlyWhenAsked" "0.0.0.0 4318" "$(head -n 1 <<<"$out")"
out="$(render web TICKFORGE_PUBLISH_IP=0.0.0.0)"
expect "publicWebIsPublished" "0.0.0.0 3000" "$(head -n 1 <<<"$out")"

out="$(render web)"
expect "defaultGatewayPortReachesWeb" "8080" "$(tail -n 1 <<<"$out")"
out="$(render web TICKFORGE_GATEWAY_PORT=18080)"
expect "customGatewayPortReachesWeb" "18080" "$(tail -n 1 <<<"$out")"

if ((fails)); then
  echo "compose-config: $fails check(s) failed" >&2
  exit 1
fi
echo "compose-config: all checks passed"

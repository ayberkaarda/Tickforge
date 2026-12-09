# Observability

The gateway exports traces and metrics over OTLP to an OpenTelemetry Collector,
which fans out to Prometheus (metrics) and Tempo (traces). Grafana reads both;
its datasources and the dashboard are provisioned from files, so nothing has to
be clicked. Logs are JSON lines on stdout and carry the `trace_id` of the trace
they were written in.

```mermaid
flowchart LR
  GW["gateway"] -- "OTLP/HTTP :4318<br/>metrics every 5 s, sampled traces" --> COL["otel-collector"]
  COL -- "scrape :8889" --> PROM["Prometheus"]
  COL -- "OTLP/gRPC :4317" --> TEMPO["Tempo"]
  PROM --> GRAF["Grafana<br/>provisioned dashboard"]
  TEMPO --> GRAF
```

![Grafana dashboard](images/grafana.png)

## Running it

The stack is the `observability` Compose profile, so the default `up` (and the CI
smoke test) does not start it:

```bash
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up -d --wait
```

| Service | URL on the host | Notes |
|---|---|---|
| Grafana | http://localhost:3001 | Read-only: anonymous Viewer, home dashboard "Tickforge gateway". Login form and basic auth are off (see below). |
| Prometheus | http://localhost:9090 | Scrapes the collector every 5 s. |
| OTLP/HTTP | http://localhost:4318 | For a gateway running outside Compose. |

Every port is published on `127.0.0.1` only. To expose them deliberately (for
example to another machine on a trusted network) set `TICKFORGE_PUBLISH_IP`
(e.g. `0.0.0.0`). With `TICKFORGE_PUBLIC_WS` empty, a terminal opened at
`http://mybox.lan:3000` connects to `ws://mybox.lan:8080/ws`. Allow the LAN
hostname explicitly with `TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000`.
WebSocket upgrades automatically allow a matching non-loopback IP literal.
The gateway logs a sample of Origin rejections at info level.
See [the browser Origin policy](PROTOCOL.md#browser-origins).

The OTLP receiver is the exception to `TICKFORGE_PUBLISH_IP`: it accepts writes
without authentication, so anyone who reaches it can feed the dashboards made-up
metrics and traces. It stays on loopback whatever `TICKFORGE_PUBLISH_IP` says and
moves only with its own `TICKFORGE_OTLP_PUBLISH_IP`; publish it only to a network
whose every host you trust.

Prometheus runs without `--web.enable-lifecycle`, so its `/-/quit` and
`/-/reload` endpoints are off.

Grafana is a viewer, not an admin console: anonymous users get the Viewer role,
and both the login form and basic auth are disabled, so the admin account cannot
be used over the network whatever its password. To administer it, set
`TICKFORGE_GRAFANA_ADMIN_PASSWORD` to a password of your own together with
`TICKFORGE_GRAFANA_LOGIN_DISABLED=false` (and `TICKFORGE_GRAFANA_BASIC_AUTH=true`
for the API), and keep the port on loopback.

Every published port can be moved with an environment variable
(`TICKFORGE_GRAFANA_PORT`, `TICKFORGE_PROMETHEUS_PORT`, `TICKFORGE_OTLP_PORT`,
and `TICKFORGE_GATEWAY_PORT` / `TICKFORGE_WEB_PORT` for the app), and image tags
with `TICKFORGE_TAG`, so a second copy of the stack can run next to another
project with `-p <name>`. The web terminal's browser WebSockets (and the page
CSP) follow `TICKFORGE_GATEWAY_PORT`, so the second copy's terminal talks to its
own gateway; `TICKFORGE_PUBLIC_WS` sets a full gateway URL instead.

Each service has a healthcheck and starts only after what it depends on is
healthy: Tempo, then the collector, then Prometheus, then Grafana. The collector
and Tempo images are distroless; a one-shot `healthtools` service copies a
static busybox into a shared volume so their healthchecks can make an HTTP
request.

### Without a collector

Export is switched on by `OTEL_EXPORTER_OTLP_ENDPOINT` (Compose sets it to
`http://otel-collector:4318`; set it empty to turn export off). Exporters run on
their own threads with bounded queues: when the collector is missing or down,
batches are dropped and the gateway keeps serving. Nothing on the order path
waits for telemetry. On exit the final flush is given at most 2 s
(`Telemetry::SHUTDOWN_TIMEOUT`), so a collector that accepts connections but
never answers cannot hold the gateway past Compose's 10 s stop grace period
(`tests/telemetry_dead_collector.rs`).

| Variable | Default | Meaning |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset (Compose: the collector) | OTLP/HTTP base URL; unset or empty disables export. |
| `OTEL_SERVICE_NAME` | `tickforge-gateway` | Service name on traces and metrics. |
| `TICKFORGE_TRACE_RATIO` | `0.01` | Share of root traces kept (parent-based ratio sampler). |
| `TICKFORGE_METRICS_INTERVAL_MS` | `5000` | Metric export period. |
| `RUST_LOG` | `info` | Log filter. |
| `TICKFORGE_ENGINE_IDLE` | engine default (`park`) | Engine thread when idle: `park` (spin about 1 024 empty polls, then park until a command arrives), `park:<n>` (n polls), or `busy-spin` (never sleeps). |
| `TICKFORGE_BRIDGE_BUSY_POLL_MS` | `0` | Keep the bridge thread polling this many ms after work instead of parking; see [Tail latency](#tail-latency). |

## Metrics

OTel names, with the name Prometheus shows after the collector's translation.

| Metric | Prometheus | Type | Labels | Meaning |
|---|---|---|---|---|
| `tickforge.orders` | `tickforge_orders_total` | counter | `kind` = new, amend, cancel | Commands handed to the engine; `rate()` is orders/s. |
| `tickforge.match.latency` | `tickforge_match_latency_microseconds_*` | histogram (µs) | | t0 (gateway accept) to t1 (last engine event at the bridge), the same span as `/stats`. |
| `tickforge.match.stage_latency` | `tickforge_match_stage_latency_microseconds_*` | histogram (µs) | `stage` = inbox, bridge, engine | The same latency split by stage (below). |
| `tickforge.book.levels` | `tickforge_book_levels` | gauge | `side` = bid, ask | Price levels in the L2 book. |
| `tickforge.book.quantity` | `tickforge_book_quantity` | gauge | `side` | Open quantity per side. |
| `tickforge.ring.occupancy` | `tickforge_ring_occupancy` | gauge | `ring` = inbound, outbound, command_queue | Peak slots in use since the previous export (see note). |
| `tickforge.ring.capacity` | `tickforge_ring_capacity` | gauge | `ring` | Slots of each ring. |
| `tickforge.connections` | `tickforge_connections` | gauge | | Open WebSocket connections. |
| `tickforge.md.subscribers` | `tickforge_md_subscribers` | gauge | | Market-data subscriptions. |
| `tickforge.rejects` | `tickforge_rejects_total` | counter | `reason` (wire names, e.g. `unknown_order`, `overloaded`, `rate_limited`) | Rejected requests, gateway-local and engine. |
| `tickforge.thread.cpu_wait` | `tickforge_thread_cpu_wait_seconds_total` | counter (s) | `thread` = engine, bridge, tokio, other | Time the threads were runnable but had no CPU (Linux `schedstat`; zero elsewhere). |

Latency stages, each measured on the bridge thread:

- `inbox`: t0 to the bridge taking the command off its queue (the hand-off from
  the connection's tokio task to the bridge thread, including waking it).
- `bridge`: dequeue to the push onto the engine's inbound ring (ownership checks,
  id assignment, backlog while the ring is full).
- `engine`: inbound ring push to the arrival of the command's last event at the
  bridge (engine pick-up, matching, outbound ring, bridge polling).

Ring occupancy note: both engine rings are sampled by the bridge (`CommandSender::queued`
after every push, `EventReceiver::queued` before every read); the series is the
peak since the previous export. `command_queue` is the bridge's input queue at
export time.

The histogram buckets run from 5 µs to 100 ms, so Prometheus percentiles are
interpolated; `GET /stats` keeps exact HDR percentiles since start.

### `/stats` latency fields

`GET /stats` keeps `latency` (every command since the gateway started, exact
HDR percentiles) and adds `latency_window` (same shape: `count`, `p50_us`,
`p99_us`, `p999_us`, `max_us`) over the most recent completed window of
`latency_window_s` seconds (10); `count` is 0 when that window had no commands.
Use `latency_window` for a live display: the cumulative figures keep a single
bad minute forever.

The bridge records into one small "delta" histogram. `/stats` (and a 1 s
background tick, so the window keeps moving without readers) swaps it out in
O(1) and merges it into the cumulative and rolling histograms under a separate
lock, so a `/stats` request never makes the bridge wait for a copy or a
percentile walk. A sample lands in the 10 s window in which it was merged, at
most 1 s after it was recorded.

## Traces

Spans (all with target `gateway`; only these are exported):

- `order`: one per order command, opened when the gateway accepts it and closed
  by the bridge when the engine has answered. Attributes: `kind`, `order_id`,
  `engine_seq`, `latency_us`, `inbox_us`, `engine_us`. Orders on a WebSocket are
  root spans (a session lives for hours); REST orders are children of their
  request span.
- `http_request`: one per HTTP request except `/health`, with `http.route`,
  method and status.
- `ws_session`: one per WebSocket connection, from upgrade to close, with the
  session number and encoding. The client address is not exported; it appears
  only in the local `socket open` debug log.

The sampler keeps `TICKFORGE_TRACE_RATIO` of root traces (1% by default, about
5 order traces per second under the demo load). The decision is taken when the
gateway accepts an order: an unsampled order (and every order when export is
off) is handed to the bridge without a span, so the bridge thread does no
tracing work for it. `tests/telemetry_span_record_cost.rs` measures the
difference: closing a recorded order span under the JSON log layer costs about
3 µs on the bridge thread, the unsampled path about 2 ns. The dashboard lists recent
`order` traces from Tempo; Grafana's Explore view searches them with TraceQL,
e.g. `{resource.service.name="tickforge-gateway" && name="order" && span.latency_us > 1000}`.

## Logs

One JSON object per line. A line written inside a sampled trace starts with
that trace's id, so every `trace_id` in the logs can be looked up in Tempo
(lines in unsampled spans carry none). For example, with `RUST_LOG=debug`:

```json
{"trace_id":"e5b23e9d3563d499ff728c79687164b9","timestamp":"2026-12-08T22:27:08.056788Z","level":"DEBUG","fields":{"message":"socket open","session":1,"enc":"Binary","ip":"172.27.0.4"},"target":"gateway::ws","span":{"encoding":"Binary","session":1,"name":"ws_session"}}
```

Every 10 s the gateway also logs a `latency window` line (target
`gateway::latency`) with p50/p99/p99.9/max of the window, the same per stage, how
long each thread group waited for a CPU, and a stall detector for the bridge
thread (longest pass, longest gap between two polling passes, longest market-data
publish and histogram update). It is the quickest way to tell where a slow tail
comes from.

## Tail latency

Under the demo bots (about 460 orders/s) `/stats` showed a median match latency
of about 45 µs with p99 in the milliseconds and p99.9 above 10 ms. This section
records where that tail comes from.

### Method

Every command carries four timestamps (t0 accept, bridge dequeue, inbound ring
push, last event at the bridge), so each sample splits into the `inbox`,
`bridge` and `engine` stages. Next to that the gateway reads per-thread
scheduler counters from `/proc/self/task/*/schedstat` (runqueue wait,
preemptions) and runs a stall detector on the bridge thread (longest pass,
longest gap between two polling passes, longest market-data publish and
histogram update). All of it appears in the 10 s `latency window` log line and,
except the stall detector, as metrics.

Runs: Docker Desktop (WSL2 VM, 12 vCPUs) on a 6-core/12-thread desktop that was
also running other workloads, `--profile demo`, `/stats` polled once per second
like the terminal does, about 3.5 minutes and 90 000 commands per run, the
gateway restarted between runs, variants interleaved. Percentiles are `/stats`
(HDR, since start of the run), in µs.

| Variant | Runs | p50 | p99 | p99.9 | max |
|---|---|---|---|---|---|
| Before (main) | 2 | 40 / 45 | 586 / 1 237 | 4 370 / 6 250 | 16 826 / 10 641 |
| After, default (bridge parks when idle) | 4 | 34 to 46 | 212 to 7 401 | 4 932 to 18 792 | 10 207 to 104 202 |
| After, `TICKFORGE_BRIDGE_BUSY_POLL_MS=50` | 2 | 31 / 25 | 12 804 / 13 074 | 24 871 / 23 495 | 42 664 / 28 508 |
| Experiment: engine idle loop sleeps (not merged) | 2 | 81 / 83 | 176 / 262 | 420 / 1 452 | 3 205 / 9 544 |

### Findings

- **The tail is lost CPU time, not gateway work.** In slow windows the
  bridge's stall detector shows gaps of 10 to 30 ms between two polling passes
  (a `yield` that returns tens of milliseconds later) and single passes,
  market-data publishes or histogram updates of several milliseconds, while the
  guest kernel reports almost no runqueue wait for that thread. The thread was
  "running" but its virtual CPU was not: the host preempted the vCPU. Both the
  `inbox` and the `engine` stage blow up in the same windows, and the bad windows
  come and go with load on the host, not with gateway load.
- **Spinning makes it worse on a shared host.** The engine thread never sleeps
  (its backoff ends in an endless `yield` loop), so its vCPU always looks busy and
  is preempted for a whole host time slice. Keeping the bridge hot as well
  (`bridge_busy_poll`) removed the thread wake-up from the median (`inbox` p50
  30 µs to 2 µs, overall p50 45 to 25 µs) but raised p99 to about 13 ms in both
  runs. Letting the engine sleep when idle (an experiment on a copy of the
  engine: after about 1 000 empty polls it sleeps 50 µs) cut p99.9 to 0.4 to
  1.5 ms and max to 3 to 10 ms, at the cost of about 40 µs on the median (the
  sleep granularity).
- **Ruled out:** container CPU limits (`cpu.max` is `max`); the market-data
  mutex (median of the per-window maximum publish time 70 to 600 µs, and the
  long ones coincide with the vCPU gaps); conflation (it runs on the connection tasks
  and never takes the mutex) and snapshots (they hold it only to copy at most
  1 000 levels per side); the tokio hand-off (`inbox`
  p50 2 to 30 µs); the `/stats` request (it walked the histogram while holding
  the lock the bridge records into; see the next section).
- **Measurement artefact:** `/stats` percentiles are cumulative since start, so
  one bad minute on the host sets p99.9 and max for the rest of the process's
  life. The windowed log line and the OTel histogram (rates over 1 minute) show
  that most windows are much better than the cumulative figure.

### What changed

- Stage timestamps, thread scheduler counters, the bridge stall detector, the
  windowed `latency window` log and the OTel latency histograms (this document).
- `/stats` no longer copies or walks a histogram under the bridge's lock (O(1)
  swap of a delta histogram, merged elsewhere).
- Unsampled orders cost the bridge no tracing work (see Traces).
- `/stats` adds `latency_window` / `latency_window_s` (last completed 10 s
  window) next to the unchanged cumulative `latency`.
- `GatewayConfig::bridge_busy_poll` / `TICKFORGE_BRIDGE_BUSY_POLL_MS`: keep the
  bridge polling for a while after work instead of parking. Off by default
  because of the measurements above; worth trying on a host with a dedicated,
  isolated core for the bridge.
- Matching semantics are unchanged.

### Engine idle parking

The engine now spins for about 1 024 empty polls and then parks until a command
arrives (`TICKFORGE_ENGINE_IDLE`, default `park`). Re-measured the same way,
three interleaved rounds of 3 minutes each (µs; the windowed columns pool the
10 s `latency_window` values of all rounds; `main` predates that field):

| Variant | Cumulative p50 / p99 / p99.9 / max per run | Windows: median p50 / p99 / p99.9 / max | Windows: 90th percentile p99 / p99.9 / max |
|---|---|---|---|
| main (engine spins) | 34/616/2 843/7 008, 33/377/2 269/8 995, 33/142/1 099/4 817 | n/a | n/a |
| branch, engine parks (default) | 62/510/6 816/24 691, 61/808/9 028/26 673, 57/112/414/1 579 | 60 / 116 / 450 / 1 100 | 968 / 5 599 / 10 592 |
| branch, `busy-spin` | 37/4 747/10 125/25 379, 35/129/1 038/4 297, 35/136/1 065/3 912 | 35 / 175 / 1 285 / 2 568 | 3 607 / 10 273 / 13 394 |

Parking costs about 25 µs on the median (the wake-up) and makes the typical
10 s window's tail 2 to 3 times smaller than spinning; the worst windows of
every variant still reach 5 to 25 ms, because the host's own stalls dominate
them. On this host the effect is real in the windowed data but within the noise
of the cumulative figures.

<div align="center">

# Tickforge

**A deterministic Rust matching engine that matches limit and market orders by price-time priority on one core, streams trades and depth to a live web terminal, and publishes honest latency numbers.**

English | [Türkçe](README.tr.md)

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Tickforge web terminal during a sweep: headline, last price, depth chart, order book, latency panel and trade tape" width="900">

</div>

> **Status.** Phases P0 to P5 are built: the engine with a baseline and an optimised book, the threaded runtime with deterministic replay, the gateway with a sequenced market-data feed, the bots, the web terminal with its Engine page, and an observability profile. The optional modules M6 (property tests), M3 (self-trade prevention and risk), M1 (journal and snapshots) and M4 (latency lab) are built too. See [Project status](#project-status).

**Worth a look:**

- **A dense order book with zero allocations, fuzzed against the baseline.** The optimised book keeps a tick-indexed level array, an occupancy bitmap and a slab of orders with an intrusive list per level; a counting allocator shows 0 allocations over 400k commands after warm-up (the `BTreeMap` baseline makes about 42k). A differential test runs the same 1M-command seeded stream through both books and a narrow 64-tick window and compares every event ([ADR 0003](docs/adr/0003-optimised-book.md)).
- **Deterministic replay.** The engine is single-threaded and has no async code. A recorded stream of 1,000,000 commands replays to the same output hash, `0x9b98f41b573bc4c5`, through both books, with and without the ring buffers.
- **An own SPSC ring, checked by miri.** The gateway and the engine talk only through pre-allocated, cache-padded single-producer/single-consumer rings with Release/Acquire ordering; CI runs the ring's tests under miri with strict provenance ([ADR 0002](docs/adr/0002-spsc-ring-buffer.md)).
- **A gateway that is attacked in its own tests.** Floods, malformed and oversized input, and cross-session tampering are covered by attack tests: rate limits, size limits, connection and subscription caps, owner checks, cancel-on-disconnect and back-pressure as `overloaded` rejects ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **A 60 fps canvas terminal.** Depth chart, ladder and trade tape are drawn on Canvas once per animation frame from a conflated feed (latest depth per level every 50 ms); every message carries a sequence number, so the client detects gaps and resyncs from a snapshot.
- **Honest latency numbers.** HDR histograms with p50, p99, p99.9 and max, an open-loop load test that counts coordinated omission, and a written-up investigation of where the tail comes from on a shared host ([docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency)).
- **Price-time priority on integers.** Strict FIFO inside each price level, an amend that increases quantity loses its place, and prices and quantities are integer ticks and lots, never floats.

## Demo

The image at the top is the terminal during a whale sweep with the demo bots running: the depth chart breathes as market makers quote, the trade tape scrolls, the orders-per-second counter and the latency panel update live, and a large market order clears several levels before the makers re-quote. Start it yourself with the commands in [Quick start](#quick-start).

<table>
  <tr>
    <td width="50%"><img src="docs/images/engine.png" alt="Engine page: the order path from gateway to market data, baseline and dense benchmark results, determinism proof and machine spec"></td>
    <td width="50%"><img src="docs/images/grafana.png" alt="Grafana dashboard: orders per second, match latency percentiles by stage, ring occupancy and book depth"></td>
  </tr>
  <tr>
    <td align="center">Engine page (<code>/engine</code>): order path, benchmarks, determinism proof</td>
    <td align="center">Grafana dashboard from the observability profile</td>
  </tr>
</table>

![Latency lab page: live latency histogram with the percentile ladder, latency over time, ring occupancy, before and after comparisons and flamegraphs of both books](docs/images/latency.png)

*Latency lab (`/latency`): live service-time histogram and percentile ladder, per-second percentiles, ring occupancy, recorded before/after and coordinated-omission comparisons, and CPU flamegraphs per release.*

## Features

Status of each item is marked: **built** or **planned**.

- **Order book per symbol** with price levels, FIFO queues and O(1) cancel by order id: built (P1).
- **Order types:** limit, market, cancel and cancel-replace (amend): built (P1).
- **Invariant checker** in debug builds (best bid below best ask after every event, level totals equal to the sum of their orders): built (P1).
- **Engine thread with ring buffers,** a sequencer and a deterministic replay test: built (P2).
- **Gateway:** WebSocket and REST order entry, execution reports, snapshot and delta feed with sequence numbers and gap recovery, conflation for UI clients: built (P3).
- **Bots:** market makers that quote around a random-walk fair value and skew by inventory, Poisson takers, and an occasional "whale" that sweeps the book: built (P4).
- **Web terminal:** depth chart, order ladder, trade tape, throughput counter, latency panel and an own-orders panel, plus an Engine page with the order path and the benchmark results: built (P4, P5).
- **Performance pass and observability:** dense tick-array book next to the `BTreeMap` baseline, criterion benches and a load harness, OpenTelemetry metrics and traces to Prometheus, Tempo and a provisioned Grafana dashboard: built (P5).
- **Property-based tests** that drive random order streams through both books and a naive reference engine: built (M6).
- **Self-trade prevention and pre-trade risk** (STP modes, order size, notional, price bands, position limits, per-account): built (M3).
- **Event-sourced journal with snapshots:** every command journaled off the engine thread with group-commit fsync, periodic book snapshots, and recovery to the exact same book after a crash (tested by killing a process mid-stream): built (M1).
- **Latency lab page:** a live HDR histogram with a percentile ladder, per-second p50/p99/p99.9, engine ring occupancy, before/after and closed/open-loop comparisons from the load harness, and CPU flamegraphs of both books recorded per release (`scripts/flamegraph.sh`): built (M4).
- **Further ideas:** advanced order types, more bot strategies, historical replay and multi-symbol sharding: not scheduled.

## Architecture

```mermaid
flowchart LR
  subgraph Clients
    WEB["Web terminal<br/>Next.js + Canvas/WebGL"]
    BOTS["Bots<br/>market makers, takers"]
  end
  subgraph Gateway["Gateway (Axum, tokio)"]
    WSIN["WS / REST order entry<br/>validation, rate limit"]
    MD["Market-data publisher<br/>WS fan-out, conflation"]
  end
  subgraph Core["Engine thread (pinned core)"]
    RBIN[["Inbound ring buffer<br/>SPSC, pre-allocated"]]
    SEQ["Sequencer<br/>assigns seq no."]
    ME["Matching engine<br/>price-time priority"]
    RBOUT[["Outbound ring buffer"]]
  end
  JRN[("Journal (M1)<br/>append-only file")]
  OTEL["OTel → Prometheus / Grafana"]

  WEB -- orders --> WSIN
  BOTS -- orders --> WSIN
  WSIN --> RBIN --> SEQ --> ME --> RBOUT --> MD
  MD -- "trades, L2 deltas" --> WEB
  MD -- fills --> BOTS
  SEQ -. "M1" .-> JRN
  Gateway -.-> OTEL
```

Orders enter through the gateway, cross into the engine thread through the inbound ring buffer, are sequenced and matched, and leave through the outbound ring buffer to the market-data publisher. The full critical-path sequence diagram, the components and the message list are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Tech stack

| Component | Path | Stack |
|---|---|---|
| engine | `crates/engine` | Rust, no async, no allocation on the hot path after warm-up; dense tick-array book by default, `BTreeMap` baseline kept for comparison |
| ring | `crates/ring` | SPSC ring buffer, power-of-two capacity, cache-padded head and tail |
| gateway | `crates/gateway` | Axum and tokio, WebSocket and REST; JSON for the UI, a compact binary encoding for bots |
| bots | `crates/bots` | Market-maker, taker and whale bots |
| web | `web/` | Next.js, Canvas for the depth chart and ladder, ECharts for latency histograms |
| deploy | `deploy/` | Docker Compose |
| CI | `.github/workflows` | GitHub Actions: fmt, clippy with `-D warnings`, tests |

## Quick start

The gateway and the web terminal start with one command:

```sh
docker compose -f deploy/docker-compose.yml up --build
```

Add the `demo` profile for the market-maker, taker and whale bots, and the `observability` profile for the OpenTelemetry Collector, Prometheus, Tempo and a provisioned Grafana dashboard:

```sh
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up --build
```

| Service | Port | Profile | Override |
|---|---|---|---|
| Gateway (REST, `/ws`, `/ws/bin`) | 8080 | default | `TICKFORGE_GATEWAY_PORT` |
| Web terminal (`/`, `/engine`) | 3000 | default | `TICKFORGE_WEB_PORT` |
| Grafana (anonymous viewer, dashboard "Tickforge gateway") | 3001 | observability | `TICKFORGE_GRAFANA_PORT` |
| Prometheus | 9090 | observability | `TICKFORGE_PROMETHEUS_PORT` |
| OTLP/HTTP (collector) | 4318 | observability | `TICKFORGE_OTLP_PORT` |

Ports are published on `127.0.0.1`; `TICKFORGE_PUBLISH_IP` exposes them, except the unauthenticated OTLP receiver, which moves only with `TICKFORGE_OTLP_PUBLISH_IP`. The terminal's browser WebSockets follow `TICKFORGE_GATEWAY_PORT`. The bots have no published port. Metrics, traces, logs and their settings are described in [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md).

For LAN access, set `TICKFORGE_PUBLISH_IP=0.0.0.0`. If you use a LAN hostname,
set the terminal's full browser origin explicitly, for example
`TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000`. With `TICKFORGE_PUBLIC_WS`
empty, the terminal connects to port 8080 on the host that served the page.
WebSocket upgrades automatically allow a matching non-loopback IP literal.
See [docs/PROTOCOL.md](docs/PROTOCOL.md#browser-origins).

To work on the Rust side directly:

```sh
cargo test --workspace
```

## Benchmarks

Two books run behind the same `Book` trait: the `BTreeMap` **baseline** from P1 and the **dense** tick-array book from P5 ([ADR 0003](docs/adr/0003-optimised-book.md)). The load harness sends 1,000,000 commands of the seeded replay stream (limits, markets, cancels, amends, rejects) after 100,000 warm-up commands through the threaded runtime: producer thread, inbound SPSC ring, engine thread, outbound SPSC ring, reader thread, threads not pinned. Latency is per command, from send time to the first event of that command read back, in microseconds, from an HDR histogram. Each row is the median of 3 runs.

| Book | Mode | Engine idle | Orders/s | p50 (µs) | p99 (µs) | p99.9 (µs) | Max (µs) |
|---|---|---|---|---|---|---|---|
| baseline | closed loop (1,024 in flight) | busy-spin | 14.62M | 68.22 | 107.33 | 147.20 | 166.01 |
| dense | closed loop (1,024 in flight) | busy-spin | **19.51M** | 0.60 | 57.92 | 552.96 | 710.65 |
| baseline | open loop, 1.0M/s | spin 1,024 polls, then park | 1.00M | 0.70 | 687.62 | 3,276.80 | 4,194.30 |
| dense | open loop, 1.0M/s | spin 1,024 polls, then park | 1.00M | 0.60 | 813.05 | 2,996.22 | 3,960.83 |
| baseline | open loop, 1.0M/s | busy-spin | 1.00M | 0.90 | 1,262.59 | 2,904.06 | 3,627.01 |
| dense | open loop, 1.0M/s | busy-spin | 1.00M | 0.60 | 910.85 | 3,186.69 | 3,923.97 |

The closed loop measures maximum throughput; its latency is stamped at the actual send, so it suffers from coordinated omission. The open loop follows a fixed 1,000,000/s schedule and measures from the *intended* send time, so queueing behind any stall is counted. At that load both books keep up, and the tail is OS scheduling on an unpinned, busy desktop rather than the book.

- **Book only (criterion, median throughput):** add 12.6M → 34.7M commands/s (2.8x), cancel 11.9M → 42.2M (3.5x), match 17.2M → 20.5M (1.2x), replay of 100k seeded commands 12.4M → 30.2M (2.4x), baseline → dense.
- **Zero allocations after warm-up:** a counting global allocator sees 0 allocations for the dense book over 400,000 commands after a 100,000-command warm-up; the baseline makes 42,398.
- **Determinism:** `cargo test -p engine --release determinism` replays 1,000,000 commands (18,478,244 log bytes, 2,056,225 events, 377,841 trades, 512 resting, 0 sequence gaps) through the threaded runtime and directly, with both books and a 64-tick dense window; all five runs give the hash `0x9b98f41b573bc4c5`.

**Machine:** AMD Ryzen 5 7600 (6 cores / 12 threads), Windows 11 Pro 10.0.26300, rustc 1.99.1, release build with thin LTO, measured on 9 December 2026.

These numbers were measured on a desktop with other applications running, not on an idle, isolated bench machine, so absolute figures are noisy; the ratios between the books held across runs. To reproduce:

```sh
bash scripts/loadtest.sh      # load harness, rewrites docs/benchmarks/results.md
cargo bench -p engine         # criterion: add, cancel, match, replay
```

The full report is in [docs/benchmarks/results.md](docs/benchmarks/results.md); the same figures are on the terminal's Engine page. Latency through the gateway under the demo bots, and where its tail comes from, is in [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency).

## Testing and quality gates

| Gate | Command | What it runs |
|---|---|---|
| format | `cargo fmt --check` | rustfmt |
| lint | `cargo clippy --workspace -- -D warnings` | clippy with warnings as errors |
| tests | `cargo test --workspace` | unit and scenario tests |
| determinism | `cargo test -p engine --release determinism` | replay of the 1M-command seeded stream through both books, pinned output hash |

Pull requests and pushes to `main` run these gates in CI, and a pull request is merged only when CI is green.

## Project status

| Phase | Scope | Status |
|---|---|---|
| P0 | Skeleton: Cargo workspace, Next.js app, Compose, CI | Built |
| P1 | Book and matching (BTreeMap baseline), scenario tests, invariant checker | Built |
| P2 | Engine thread, ring buffers, sequencer, deterministic replay | Built |
| P3 | Gateway and market data, snapshot and delta feed, gap recovery | Built |
| P4 | Bots and web terminal | Built |
| P5 | Performance pass (dense book), benchmarks, Engine page, observability profile | Built |
| M6 | Property-based tests against a reference engine | Built |
| M3 | Self-trade prevention and pre-trade risk | Built |
| M1 | Event-sourced journal and snapshots | Built |
| M4 | Latency lab page | Built |

The current state is tracked in [docs/STATUS.md](docs/STATUS.md).

### Design decisions

Architecture decision records live in [docs/adr/](docs/adr/); the template is [docs/adr/0000-template.md](docs/adr/0000-template.md).

- [ADR 0001: Order book data structures](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: SPSC ring buffer between gateway and engine](docs/adr/0002-spsc-ring-buffer.md)
- [ADR 0003: Optimised order book](docs/adr/0003-optimised-book.md)
- [ADR 0004: Self-trade prevention in the matching engine](docs/adr/0004-self-trade-prevention.md)
- [ADR 0005: Input journal and book snapshots](docs/adr/0005-input-journal-and-snapshots.md)

Planned topic: conflation.

## Project structure

```text
Tickforge/
├── crates/
│   ├── engine/            Order book and matching engine
│   ├── ring/              SPSC ring buffer
│   ├── gateway/           Axum WebSocket and REST order entry, market-data fan-out
│   └── bots/              Market-maker, taker and whale bots
├── web/                   Next.js trading terminal
├── deploy/                Docker Compose setup
├── scripts/               Smoke test and load test scripts
├── docs/                  Architecture, status, ADRs
└── .github/workflows/     CI
```

## Documentation

| Document | Contents |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | System diagram, critical path, components, messages, design principles |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Gateway protocol: REST and WebSocket messages, market-data feed, gap recovery, limits |
| [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) | Metrics, traces and logs, the observability profile, tail latency findings |
| [docs/benchmarks/results.md](docs/benchmarks/results.md) | Load harness results with the machine spec |
| [docs/adr/0003-optimised-book.md](docs/adr/0003-optimised-book.md) | Dense order book design, criterion benches, allocation and determinism checks |
| [docs/STATUS.md](docs/STATUS.md) | Current phase, open pull request, last CI result, next step |
| [docs/adr/](docs/adr/) | Architecture decision records and the template |

## Contributing

This is a personal portfolio project and is not open for outside contributions at the moment; issues and suggestions are welcome. Work happens on one branch per change with small focused commits, and a change is merged only when the gates above are green.

## License

Released under the [MIT License](LICENSE).

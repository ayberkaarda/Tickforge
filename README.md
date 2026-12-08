<div align="center">

# Tickforge

**A deterministic Rust matching engine that matches limit and market orders by price-time priority on one core, streams trades and depth to a live web terminal, and publishes honest latency numbers.**

English | [Türkçe](README.tr.md)

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Tickforge web terminal during a sweep: headline, last price, depth chart, order book, latency panel and trade tape" width="900">

</div>

> **Work in progress.** The project is at the P0 skeleton stage: the workspace, the web app, the Compose setup and CI are being put in place. The engine, gateway, bots and terminal described below are planned and not built yet. See [Project status](#project-status).

**Worth a look:**

- **Deterministic by design.** The engine is single-threaded and has no async code, so the same input sequence always yields the same output sequence. A replay test is planned to check that an input log produces byte-identical output.
- **Price-time priority.** Strict FIFO inside each price level, and an amend that increases quantity loses its place in the queue.
- **O(1) cancel.** Orders live in a slab as an intrusive doubly linked list per level, with a pre-sized index from order id to slab slot.
- **Lock-free handoff.** The gateway and the engine talk only through pre-allocated SPSC ring buffers; there are no locks on the hot path.
- **Integer arithmetic.** Prices and quantities are integer ticks and lots, never floats.
- **Honest latency numbers.** Planned: an HDR histogram reporting p50, p99, p99.9 and max, with coordinated omission called out in the benchmark write-up.
- **A UI that is not flooded.** Market data is conflated (latest depth per level every 50 ms, trades batched), and every outbound message carries the engine sequence number so clients detect gaps and resync from a snapshot.

## Demo

A short recording of the terminal with the bots running will be added here once the terminal exists (planned, phase P4). The intended 60-second tour: the depth chart breathes as market makers quote, the trade tape scrolls, the orders-per-second counter and the p99 latency panel update live, and a large manual market order sweeps several levels before the makers re-quote.

## Features

Status of each item is marked: **built** or **planned**.

- **Order book per symbol** with price levels, FIFO queues and O(1) cancel by order id: planned (P1).
- **Order types:** limit, market, cancel and cancel-replace (amend): planned (P1).
- **Invariant checker** in debug builds (best bid below best ask after every event, level totals equal to the sum of their orders): planned (P1).
- **Engine thread with ring buffers,** a sequencer and a deterministic replay test: planned (P2).
- **Gateway:** WebSocket and REST order entry, execution reports, snapshot and delta feed with sequence numbers and gap recovery, conflation for UI clients: planned (P3).
- **Bots:** market makers that quote around a random-walk fair value and skew by inventory, Poisson takers, and an occasional "whale" that sweeps the book: planned (P4).
- **Web terminal:** depth chart, order ladder, trade tape, throughput counter, latency panel and an own-orders panel: planned (P4).
- **Performance pass and observability:** dense-array price index, benchmarks, OpenTelemetry metrics: planned (P5).
- **Optional modules:** event-sourced journal, advanced order types, self-trade prevention and pre-trade risk, a latency lab page, more bot strategies, property-based tests against a reference engine, historical replay and multi-symbol sharding: all planned.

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
| engine | `crates/engine` | Rust, no async, no allocation on the hot path after warm-up; `BTreeMap` baseline, dense tick array later |
| ring | `crates/ring` | SPSC ring buffer, power-of-two capacity, cache-padded head and tail |
| gateway | `crates/gateway` | Axum and tokio, WebSocket and REST; JSON for the UI, a compact binary encoding for bots |
| bots | `crates/bots` | Market-maker, taker and whale bots |
| web | `web/` | Next.js, Canvas for the depth chart and ladder, ECharts for latency histograms |
| deploy | `deploy/` | Docker Compose |
| CI | `.github/workflows` | GitHub Actions: fmt, clippy with `-D warnings`, tests |

## Quick start

Everything is planned to run from one command. Until the Compose setup lands, this section describes the target.

```sh
docker compose -f deploy/docker-compose.yml up --build
```

| Service | Port |
|---|---|
| Gateway | 8080 |
| Web terminal | 3000 |

To work on the Rust side directly:

```sh
cargo test --workspace
```

## Benchmarks

TBD. The plan is a published table comparing the baseline and the optimised engine (orders per second on one core, p50, p99 and p99.9 match latency) together with the machine spec, produced by `cargo bench` and a standalone load harness.

## Testing and quality gates

| Gate | Command | What it runs |
|---|---|---|
| format | `cargo fmt --check` | rustfmt |
| lint | `cargo clippy --workspace -- -D warnings` | clippy with warnings as errors |
| tests | `cargo test --workspace` | unit and scenario tests |
| determinism | `cargo test -p engine --release determinism` | replay of a recorded input log, planned (P2) |

Pull requests and pushes to `main` run these gates in CI, and a pull request is merged only when CI is green.

## Project status

| Phase | Scope | Status |
|---|---|---|
| P0 | Skeleton: Cargo workspace, Next.js app, Compose, CI | In progress |
| P1 | Book and matching (BTreeMap baseline), scenario tests, invariant checker | Planned |
| P2 | Engine thread, ring buffers, sequencer, deterministic replay | Planned |
| P3 | Gateway and market data, snapshot and delta feed, gap recovery | Planned |
| P4 | Bots and web terminal | Planned |
| P5 | Performance pass, benchmarks, observability | Planned |

The current state is tracked in [docs/STATUS.md](docs/STATUS.md).

### Design decisions

Architecture decision records live in [docs/adr/](docs/adr/); the template is [docs/adr/0000-template.md](docs/adr/0000-template.md).

- [ADR 0001: Order book data structures](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: SPSC ring buffer between gateway and engine](docs/adr/0002-spsc-ring-buffer.md)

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
| [docs/STATUS.md](docs/STATUS.md) | Current phase, open pull request, last CI result, next step |
| [docs/adr/](docs/adr/) | Architecture decision records and the template |

## Contributing

This is a personal portfolio project and is not open for outside contributions at the moment; issues and suggestions are welcome. Work happens on one branch per change with small focused commits, and a change is merged only when the gates above are green.

## License

Released under the [MIT License](LICENSE).

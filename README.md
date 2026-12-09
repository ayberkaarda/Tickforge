<div align="center">

# Tickforge

**A deterministic Rust matching engine that matches limit and market orders by price-time priority on one core, streams trades and depth to a live web terminal, and publishes honest latency numbers.**

English | [Türkçe](README.tr.md)

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Tickforge web terminal during a sweep: headline, last price, depth chart, order book, latency panel and trade tape" width="900">

</div>

> **Status.** Phases P0 to P5 are built: the engine with a baseline and an optimised book, the threaded runtime with deterministic replay, the gateway with a sequenced market-data feed, the bots, the web terminal with its Engine page, and an observability profile. The optional modules M6 (property tests), M3 (self-trade prevention and risk), M1 (journal and snapshots) and M4 (latency lab) are built too; see [Modules](#modules). A full review of the repository followed and its findings are fixed. See [Project status](#project-status).

**Worth a look:**

- **A dense order book with zero allocations, fuzzed against the baseline.** The optimised book keeps a tick-indexed level array, an occupancy bitmap and a slab of orders with an intrusive list per level; a counting allocator shows 0 allocations over 400k commands after warm-up (the `BTreeMap` baseline makes about 42k). A differential test runs the same 1M-command seeded stream through both books and a narrow 64-tick window and compares every event ([ADR 0003](docs/adr/0003-optimised-book.md)).
- **Deterministic replay.** The engine is single-threaded and has no async code. A recorded stream of 1,000,000 commands replays to the same output hash, `0x9b98f41b573bc4c5`, through both books, with and without the ring buffers.
- **An own SPSC ring, checked by miri.** The gateway and the engine talk only through pre-allocated, cache-padded single-producer/single-consumer rings with Release/Acquire ordering; CI runs the ring's tests under miri with strict provenance ([ADR 0002](docs/adr/0002-spsc-ring-buffer.md)).
- **A gateway that is attacked in its own tests.** Floods, malformed and oversized input, and cross-session tampering are covered by attack tests: rate limits, size limits, connection and subscription caps, owner checks, cancel-on-disconnect and back-pressure as `overloaded` rejects ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **A 60 fps canvas terminal.** The depth chart and the ladder are drawn on Canvas once per animation frame from a conflated feed (latest depth per level every 50 ms), and a browser test checks the frame rate while the market moves; every message carries a sequence number, so the client detects gaps and resyncs from a snapshot.
- **Honest latency numbers.** HDR histograms with p50, p99, p99.9 and max, an open-loop load test that counts coordinated omission, and a written-up investigation of where the tail comes from on a shared host ([docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency)).
- **Price-time priority on integers.** Strict FIFO inside each price level, an amend that increases quantity loses its place, and prices and quantities are integer ticks and lots, never floats.

## Demo

<img src="docs/images/terminal.png" alt="Tickforge web terminal on a calm market with the demo bots running: headline, last price, depth chart, order ladder, throughput and latency panels, and the trade tape" width="900">

The terminal on a calm market with the demo bots running: market makers quote around a moving fair value, takers trade against them, and the depth chart, ladder, tape, orders-per-second counter and latency panel update live. The image at the top is the same view during a whale sweep, when a large market order clears several levels before the makers re-quote. Start it yourself with the commands in [Quick start](#quick-start).

## Features

- **Single-symbol order book.** Price levels with FIFO queues and O(1) cancel by order id; a `BTreeMap` baseline and a dense tick-array book run behind the same `Book` trait, with the dense book as the default.
- **Order types.** Limit, market, cancel and cancel-replace (amend).
- **Invariant checker.** In debug builds, after every event: best bid below best ask, and level totals equal to the sum of their orders.
- **Engine thread with ring buffers.** A sequencer assigns every command its engine sequence number, and a test replays a recorded stream to a pinned output hash.
- **Gateway.** WebSocket (JSON on `/ws`, binary postcard on `/ws/bin`) and REST order entry, execution reports to the owner of each order, and a snapshot and delta feed with sequence numbers, gap recovery and per-subscription conflation ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **Sessions and accounts.** REST sessions with bearer tokens, cancel-on-disconnect, and named accounts that several sessions can share for risk limits, positions and self-trade prevention ([Accounts](docs/PROTOCOL.md#accounts)).
- **Bots.** Market makers that quote around a random-walk fair value and skew by inventory, Poisson takers, and an occasional "whale" that sweeps the book.
- **Web terminal.** Depth chart, order ladder, trade tape, throughput counter, latency panel and an own-orders panel, plus an Engine page with the order path, the benchmark results and the determinism proof, and a Latency lab page.
- **Benchmarks.** Criterion benches for the book and a load harness that runs closed and open loop through the threaded runtime ([Benchmarks](#benchmarks)).
- **Observability.** OpenTelemetry metrics and traces from the gateway to Prometheus, Tempo and a provisioned Grafana dashboard, and JSON logs that carry the trace id ([Observability](#observability)).

Optional modules (property tests, self-trade prevention and pre-trade risk, the journal and snapshots, the latency lab) are described under [Modules](#modules).

Non-goals: more than one symbol per engine, connectivity to real exchanges or real money, and floating-point prices or quantities.

## Architecture

```mermaid
flowchart LR
  subgraph Clients
    WEB["Web terminal<br/>Next.js + Canvas"]
    BOTS["Bots<br/>market makers, takers"]
  end
  subgraph Gateway["Gateway (Axum, tokio)"]
    WSIN["WS / REST order entry<br/>validation, rate limit"]
    MD["Market-data publisher<br/>WS fan-out, conflation"]
  end
  subgraph Core["Engine thread"]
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

## Screenshots

The terminal, Engine and Latency lab images are captured from the running stack in headless Chromium by [`web/e2e/screens.spec.ts`](web/e2e/screens.spec.ts), which runs only with `SCREENSHOTS=1` so CI never rewrites them. The Grafana image shows the dashboard of the `observability` profile.

### Terminal during a sweep

A whale's market order has just cleared several ask levels: the headline reports the sweep, the depth chart and ladder show the thinned side, and the tape shows the trades it printed.

![Terminal during a sweep](docs/images/terminal-sweep.png)

### Terminal on a calm market

The same page between sweeps, with the makers quoting both sides and the tape filling with taker trades.

![Terminal on a calm market](docs/images/terminal.png)

### Engine page

The `/engine` page: the order path from gateway to market data, the baseline and dense benchmark results, the determinism proof and the machine the numbers were measured on.

![Engine page: order path, benchmark results, determinism proof and machine spec](docs/images/engine.png)

### Latency lab

The `/latency` page: live service-time histogram and percentile ladder, per-second percentiles, ring occupancy, recorded before/after and coordinated-omission comparisons, and CPU flamegraphs per release.

![Latency lab page: live latency histogram with the percentile ladder, latency over time, ring occupancy, before and after comparisons and flamegraphs of both books](docs/images/latency.png)

### Grafana dashboard

The provisioned dashboard of the observability profile: orders per second, match latency percentiles by stage, ring occupancy and book depth.

![Grafana dashboard: orders per second, match latency percentiles by stage, ring occupancy and book depth](docs/images/grafana.png)

## Modules

Optional modules built on top of the core engine. Each one has its own decision record or document section.

### Property tests (M6)

The matching rules are written down in [Matching rules](docs/PROTOCOL.md#matching-rules), and a deliberately naive reference engine (one flat `Vec`, linear scans) is written from that section. Property tests drive random streams from a shared generator (an optional pre-seeded book, prices clustered around a moving mid, boundary prices and quantities, duplicate and unknown ids, amends of orders with others queued behind them, market orders larger than the book, cancel storms) through the reference engine, the baseline book, the dense book and a 64-tick dense book, and require identical events and state, the invariants, quantity conservation and an L2 book rebuilt from the deltas. Failures shrink to a few steps; injected bugs in the dense book are each caught.

Try it: `cargo test -p engine --release --test property` (2048 cases in release, 256 in debug; `PROPTEST_CASES` scales it).

### Self-trade prevention and pre-trade risk (M3)

Self-trade prevention lives in the engine, inside the matching loop of both books, and is chosen per incoming order: `none`, `cancel_newest`, `cancel_oldest` or `cancel_both`, between all orders of one account. An order it removes gets an ordinary `cancelled` report with reason `self_trade`, and the pinned determinism hash is unchanged ([ADR 0004](docs/adr/0004-self-trade-prevention.md)). In the gateway every new order and amend passes pre-trade risk checks per account before it reaches the engine: order size, notional, a price band and a position limit that covers the position plus everything open on the side that would grow it. The checks run on the bridge thread, the single point where commands are ordered, so no other order can use the same room in between ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).

Try it: `cargo test -p engine --test self_trade` pins the event order of each mode, and `cargo test -p gateway --test risk --test attack_risk` covers the risk checks.

### Journal and snapshots (M1)

The engine's input is journaled, not its output, and all I/O stays off the engine thread: a tap pushes each command onto an SPSC ring to a writer thread, which appends checksummed records, fsyncs at most every 5 ms and replays the commands into a shadow book that it snapshots every 250,000 commands. Recovery loads the newest valid snapshot and replays the rest; a torn final record is cut off, any other damage is an error. The gateway recovers before it serves, cancels the recovered resting orders (sessions are not durable) and continues engine sequence numbers and order ids, which are never reused across restarts ([ADR 0005](docs/adr/0005-input-journal-and-snapshots.md), [Restart with a journal](docs/PROTOCOL.md#restart-with-a-journal)).

Try it, with the demo stack running (`--profile demo`): `bash scripts/journal-crash.sh` kills the gateway container with `SIGKILL`, starts it again and checks that it recovered at least everything the journal had written. CI runs the same script.

### Latency lab (M4)

The gateway serves `GET /latency`: window and cumulative HDR histograms, a p50-to-max ladder, 120 s of per-second percentiles and the inbound and outbound ring occupancy. The web `/latency` page polls it every second and adds the recorded load-harness comparisons (baseline against dense, closed against open loop) and CPU flamegraphs of both books per release.

Try it: start the stack with the demo profile and open http://localhost:3000/latency. `bash scripts/flamegraph.sh` records new flamegraphs in a Linux container and writes them to `web/public/flamegraphs/<version>/`.

![Latency lab page: live latency histogram with the percentile ladder, latency over time, ring occupancy, before and after comparisons and flamegraphs of both books](docs/images/latency.png)

The endpoint and its fields: [`GET /latency`](docs/PROTOCOL.md#get-latency).

## Tech stack

| Component | Path | Stack |
|---|---|---|
| engine | [`crates/engine`](crates/engine) | Rust, no async, no allocation on the hot path after warm-up; dense tick-array book by default, `BTreeMap` baseline kept for comparison; journal and snapshots; criterion benches, proptest |
| ring | [`crates/ring`](crates/ring) | SPSC ring buffer, power-of-two capacity, cache-padded head and tail |
| gateway | [`crates/gateway`](crates/gateway) | Axum 0.8 and tokio, WebSocket and REST; JSON for the UI, postcard binary encoding for bots; HDR histograms; OpenTelemetry OTLP export |
| bots | [`crates/bots`](crates/bots) | Market-maker, taker and whale bots over tokio-tungstenite |
| web | [`web`](web) | Next.js 16, React 19, TypeScript; Canvas for the depth chart and ladder, SVG for the latency charts; Vitest, Playwright, ESLint |
| deploy | [`deploy`](deploy) | Docker Compose; OpenTelemetry Collector, Prometheus, Tempo and Grafana in the `observability` profile |
| build and CI | [`Cargo.toml`](Cargo.toml), [`rust-toolchain.toml`](rust-toolchain.toml), [`.github/workflows`](.github/workflows) | Cargo workspace, pnpm, GitHub Actions |

## Quick start

**Requirements:** Docker with Docker Compose. For working outside containers: the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (1.99.1, picked up by rustup), and Node.js 22 (the version CI uses) with pnpm 12.8.1 (`packageManager` in [`web/package.json`](web/package.json)) for the terminal.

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
| Web terminal (`/`, `/engine`, `/latency`) | 3000 | default | `TICKFORGE_WEB_PORT` |
| Grafana (anonymous viewer, dashboard "Tickforge gateway") | 3001 | observability | `TICKFORGE_GRAFANA_PORT` |
| Prometheus | 9090 | observability | `TICKFORGE_PROMETHEUS_PORT` |
| OTLP/HTTP (collector) | 4318 | observability | `TICKFORGE_OTLP_PORT` |

Ports are published on `127.0.0.1`; `TICKFORGE_PUBLISH_IP` exposes them, except the unauthenticated OTLP receiver, which moves only with `TICKFORGE_OTLP_PUBLISH_IP`. The terminal's browser WebSockets follow `TICKFORGE_GATEWAY_PORT`. The bots have no published port. `scripts/smoke.sh` checks a running stack (gateway and web health, the terminal's index page).

For LAN access, set `TICKFORGE_PUBLISH_IP=0.0.0.0`. If you use a LAN hostname, set the terminal's full browser origin explicitly, for example `TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000`. With `TICKFORGE_PUBLIC_WS` empty, the terminal connects to port 8080 on the host that served the page. WebSocket upgrades automatically allow a matching non-loopback IP literal. See [Browser origins](docs/PROTOCOL.md#browser-origins).

Every endpoint and message is listed in [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Observability

The `observability` compose profile adds an OpenTelemetry Collector, Prometheus, Tempo and Grafana with a provisioned dashboard:

```sh
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up -d --wait
```

Grafana is on http://localhost:3001 (anonymous viewer, home dashboard "Tickforge gateway") and Prometheus on http://localhost:9090, both bound to `127.0.0.1`. The gateway exports over OTLP to the collector, which fans out to Prometheus and Tempo. Without the profile, or with `OTEL_EXPORTER_OTLP_ENDPOINT` empty, export is off; exporters run on their own threads with bounded queues, so nothing on the order path waits for telemetry.

- **Metrics.** Orders handed to the engine by kind (`tickforge_orders_total`), match latency in total and by stage (inbox, bridge, engine), book levels and quantity per side, ring occupancy and capacity, open connections, market-data subscribers, rejects by reason, and the time each thread group waited for a CPU.
- **Traces.** One `order` span per order command from gateway accept to the engine's answer, plus `http_request` and `ws_session` spans; 1% of root traces are kept by default (`TICKFORGE_TRACE_RATIO`). Search them in Grafana under Explore, data source Tempo.
- **Logs.** JSON lines on stdout; a line written inside a sampled trace carries its `trace_id`. Every 10 s the gateway logs a latency window with per-stage percentiles and a stall detector for the bridge thread.

<img src="docs/images/grafana.png" alt="Grafana dashboard: orders per second, match latency percentiles by stage, ring occupancy and book depth" width="900">

Every metric, the trace layout, the settings and the tail latency findings are in [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md).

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

## Running tests

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test -p engine --release --locked determinism   # 1M-command replay, pinned output hash

# The ring under miri (nightly toolchain with the miri component)
MIRIFLAGS=-Zmiri-strict-provenance cargo +nightly miri test -p tickforge-ring --locked -- --skip two_thread_stress

cd web
pnpm install --frozen-lockfile
pnpm lint && pnpm exec tsc --noEmit && pnpm test && pnpm build
pnpm exec playwright install chromium   # once
pnpm e2e                                # browser end-to-end tests against a running stack
```

rustup picks the toolchain from `rust-toolchain.toml`; miri needs a nightly toolchain with the `miri` component. The gateway's tests start the engine in process, so the Rust tests need no running stack. The end-to-end tests run headless Chromium against a running stack, the terminal at `WEB_URL` (default http://localhost:3000) and the gateway at `GATEWAY_URL` (default http://localhost:8080); with the `demo` profile they use the bots' activity, without it they drive the market themselves.

## CI

One workflow, `ci`, runs on pull requests and on pushes to `main`, with a read-only token:

- **rust:** the toolchain from `rust-toolchain.toml`, then `cargo fmt`, `cargo clippy` with `-D warnings` on all targets, `cargo test --workspace` and the 1M-command determinism test in release.
- **miri:** the ring's tests under miri on nightly with `-Zmiri-strict-provenance`, without the two-thread stress test.
- **web:** pnpm and Node 22, `pnpm install --frozen-lockfile`, then lint, `tsc --noEmit`, the unit and component tests and the production build.
- **docker:** after rust and web, the script and Compose checks in `scripts/tests`, then the images are built, the stack is started and `scripts/smoke.sh` checks it.
- **demo profile:** the same job starts the bots on that stack.
- **Playwright end-to-end and frame timing:** headless Chromium against the running stack: an order entered, amended and cancelled in the terminal, the Engine page, the Latency lab, and depth and ladder redrawing at 60 fps while the market moves. Traces are uploaded when a test fails.
- **Journal crash recovery:** `scripts/journal-crash.sh` kills the gateway container with `SIGKILL` and checks that it recovers from the journal.

A pull request is merged only when CI is green.

## Security notes

Tickforge is a demo venue: it runs safely on your own machine, and the gateway is hardened for hostile clients, but accounts are self-service and there is no identity behind them.

- **Bound to loopback.** The gateway binary binds `127.0.0.1` by default (`TICKFORGE_BIND`), and Compose publishes every port on `127.0.0.1`. `TICKFORGE_PUBLISH_IP` exposes them deliberately; the OTLP receiver, which accepts writes without authentication, stays on loopback unless `TICKFORGE_OTLP_PUBLISH_IP` moves it ([Running it](docs/OBSERVABILITY.md#running-it)).
- **Owner checks.** REST session tokens and account keys are 256 bits from the OS random source. An order belongs to the session that placed it: another session gets the same `404 unknown_order` as for an id that does not exist. Session expiry, `DELETE /session` and a closed WebSocket cancel the session's live orders ([Endpoints](docs/PROTOCOL.md#2-endpoints)).
- **Browser origins.** State-changing REST routes and WebSocket upgrades check the `Origin` against an allow-list; a forbidden, opaque or repeated Origin gets `403` before any account or session is allocated ([Browser origins](docs/PROTOCOL.md#browser-origins)).
- **Rate and size limits.** Per-connection and per-IP token buckets for messages and for bytes, a 4096-byte message limit and a 16 KiB hard frame limit, connection caps (1024 WebSockets, 64 per IP; 4096 TCP connections, 128 per IP), 5 s HTTP header and body timeouts, market-data subscription caps, 1000 open orders per owner and 128 accounts per IP. The client IP is the TCP peer; forwarding headers are ignored ([Errors and hardening](docs/PROTOCOL.md#6-errors-and-hardening)).
- **Back-pressure instead of unbounded queues.** A full command queue rejects orders with `overloaded` and never pushes into the engine; a client that stops reading is closed within the write timeout and frees its slots.
- **Pre-trade risk.** Order size, notional, price band and position limits per account, checked before an order reaches the engine ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).
- **Read-only observability.** Grafana gives anonymous users the Viewer role with the login form and basic auth off; Prometheus runs without its lifecycle endpoints.
- **Containers and pages.** The gateway, bots and web images run as non-root users, and the web terminal sends a per-request Content-Security-Policy.

A full correctness and security review of the repository was carried out (dynamic attacks on a local stack, static review per vulnerability class, each finding verified independently). It found 6 medium and 21 low issues and no critical or high ones; all are fixed with regression tests in PRs #11 to #19. The gateway has no TLS of its own; put a TLS reverse proxy in front before serving other machines.

## Project status

| Phase | Scope | Status |
|---|---|---|
| P0 | Skeleton: Cargo workspace, Next.js app, Compose, CI | Built |
| P1 | Book and matching (BTreeMap baseline), scenario tests, invariant checker | Built |
| P2 | Engine thread, ring buffers, sequencer, deterministic replay | Built |
| P3 | Gateway and market data, snapshot and delta feed, gap recovery | Built |
| P4 | Bots and web terminal | Built |
| P5 | Performance pass (dense book), benchmarks, Engine page, observability profile | Built |

Optional modules ([Modules](#modules)):

| Module | Scope | Status |
|---|---|---|
| M6 | Property-based tests against a reference engine | Built |
| M3 | Self-trade prevention and pre-trade risk ([ADR 0004](docs/adr/0004-self-trade-prevention.md)) | Built |
| M1 | Event-sourced journal and snapshots ([ADR 0005](docs/adr/0005-input-journal-and-snapshots.md)) | Built |
| M4 | Latency lab page | Built |

Further ideas, not scheduled: advanced order types, more bot strategies, historical replay and multi-symbol sharding.

The current state is tracked in [docs/STATUS.md](docs/STATUS.md).

### Design decisions

Architecture decision records live in [docs/adr/](docs/adr/); the template is [docs/adr/0000-template.md](docs/adr/0000-template.md).

- [ADR 0001: Order book data structures](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: SPSC ring buffer between gateway and engine](docs/adr/0002-spsc-ring-buffer.md)
- [ADR 0003: Optimised order book](docs/adr/0003-optimised-book.md)
- [ADR 0004: Self-trade prevention in the matching engine](docs/adr/0004-self-trade-prevention.md)
- [ADR 0005: Input journal and book snapshots](docs/adr/0005-input-journal-and-snapshots.md)

Planned topic: conflation.

### Known limitations

- **One symbol per engine.** Each engine runs a single-symbol book; multi-symbol sharding is not scheduled.
- **Sessions do not survive a restart.** Sessions, REST tokens and accounts are not journaled. After a restart, resting orders are cancelled, the book starts empty and the feed sequence starts again at 0 ([Restart with a journal](docs/PROTOCOL.md#restart-with-a-journal)).
- **Durability is asynchronous.** Execution reports are sent before the command is written. A process crash can lose commands the writer had not written yet (usually none), and power loss also the last few milliseconds; their engine sequence numbers are then issued again. Order ids are never reused after a process crash; after power loss that is best effort.
- **Journal edge cases.** A lost reservation file combined with a smaller ring, several snapshots damaged at once, an unusable intermediate snapshot and read-only recovery without a lock file are not fully protected against ([ADR 0005, Known limits](docs/adr/0005-input-journal-and-snapshots.md#known-limits)).
- **Self-service accounts.** The per-IP account cap bounds how far risk limits multiply, but does not tie an account to a person ([Accounts](docs/PROTOCOL.md#accounts)).
- **Self-trade prevention is per account.** Not per firm or trader group; a group would need a deliberate change to the order node layout ([ADR 0004](docs/adr/0004-self-trade-prevention.md)).
- **Lowering amends can overrun the position limit.** An amend that lowers quantity while fills race it can take the exposure past the limit by at most the lots filled in that window; the overrun does not add up ([Pre-trade risk](docs/PROTOCOL.md#pre-trade-risk)).
- **REST sees only immediate reports.** A REST response carries the reports its request produced; later fills of a resting REST order are delivered only to a WebSocket session.
- **Benchmarks come from a busy desktop.** Threads are not pinned and other applications were running, so absolute figures are noisy ([Benchmarks](#benchmarks)).
- **Prometheus percentiles are interpolated.** The histogram buckets run from 5 µs to 100 ms; `GET /stats` keeps exact HDR percentiles.

## Project structure

```text
Tickforge/
├── crates/
│   ├── engine/            Order book, matching engine, runtime, journal and snapshots
│   ├── ring/              SPSC ring buffer
│   ├── gateway/           Axum WebSocket and REST order entry, risk checks, market-data fan-out
│   └── bots/              Market-maker, taker and whale bots
├── web/                   Next.js trading terminal and Playwright end-to-end tests
├── deploy/                Docker Compose setup and observability configuration
├── scripts/               Smoke, load test, flamegraph and journal crash scripts, plus their checks
├── docs/                  Architecture, protocol, observability, benchmarks, status, ADRs, screenshots
└── .github/workflows/     CI
```

## Documentation

| Document | Contents |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | System diagram, critical path, components, messages, design principles |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Gateway protocol: REST and WebSocket messages, accounts, pre-trade risk, matching rules, market-data feed, gap recovery, limits, restart with a journal |
| [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) | Metrics, traces and logs, the observability profile, tail latency findings |
| [docs/benchmarks/results.md](docs/benchmarks/results.md) | Load harness results with the machine spec |
| [docs/adr/0003-optimised-book.md](docs/adr/0003-optimised-book.md) | Dense order book design, criterion benches, allocation and determinism checks |
| [docs/STATUS.md](docs/STATUS.md) | Current phase, open pull request, last CI result, next step |
| [docs/adr/](docs/adr/) | Architecture decision records and the template |

## Contributing

This is a personal portfolio project and is not open for outside contributions at the moment; issues and suggestions are welcome. Work happens on one branch per change with small focused commits, and a change is merged only when CI is green.

## License

Released under the [MIT License](LICENSE).

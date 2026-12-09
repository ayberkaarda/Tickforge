# Architecture

Tickforge is split into a thin async gateway and a single-threaded, deterministic engine. The two communicate only through pre-allocated SPSC ring buffers.

## System overview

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

## Critical path: an aggressive limit order

```mermaid
sequenceDiagram
  participant C as Client
  participant G as Gateway
  participant E as Engine thread
  participant M as Market data
  C->>G: NewOrder{BUY, px=101, qty=5, clOrdId}
  G->>G: validate, stamp t0
  G->>E: push to inbound ring
  E->>E: walk asks from best price while px >= ask and qty > 0
  E->>E: fill against FIFO queue at each level, remove empty levels
  E->>E: rest remaining qty on bid side
  E->>M: Ack, Fill x N, BookDelta, stamp t1
  M-->>C: execution reports
  M-->>C: trades + depth deltas (conflated every 50 ms for the UI)
  Note over G,E: latency = t1 - t0 recorded in HDR histogram
```

The engine walks the opposite side from the best price while the limit crosses and quantity remains, fills against the FIFO queue at each level, removes empty levels, and rests any remainder. Latency is measured from the gateway timestamp t0 to the engine output timestamp t1 and recorded in an HDR histogram.

## Components

### engine

No async and no allocation on the hot path after warm-up.

- Price levels: a `BTreeMap<Price, Level>` per side as the readable baseline. The optimised variant uses a dense array indexed by tick offset around the mid price, plus a best-price pointer.
- `Level`: an intrusive doubly linked list over a slab of `Order` nodes, giving O(1) append and O(1) cancel given the slab index.
- A pre-sized `HashMap<OrderId, SlabIndex>` for cancel lookup.
- Prices and quantities are integer ticks and lots (`i64`), never floats.

### journal (M1)

Durability without I/O on the engine thread (ADR 0005). The engine thread hands every command, with its sequence number, to a `CommandTap` just before applying it; the journal's tap pushes it onto an SPSC ring to a writer thread. The writer appends checksummed records to the open segment, writes after every drained batch, fsyncs at most every 5 ms (group commit), and replays the commands into a shadow book of its own. Every 250 000 commands it writes a snapshot of that book's resting orders (atomically, by rename) and starts a new segment; two snapshots are kept.

Recovery loads the newest valid snapshot and replays the journal after it through the normal engine, so a restarted engine has exactly the book and sequence number it had. A torn record at the end of the newest segment (a crash mid-write) is cut off; any other damage, a sequence gap or a change of book limits is an error. The gateway enables the journal with `TICKFORGE_JOURNAL_DIR`; after recovery it cancels the recovered orders (their sessions did not survive) and continues engine sequence numbers and order ids above the journaled ones.

```text
engine thread --tap--[SPSC ring]--> journal writer --> seg-<first seq>.tfj  (len, seq, command, check)
                                         '--> shadow book --> snap-<seq>.tfs (resting orders, priority order)
```

### ring

An SPSC ring buffer with power-of-two capacity, cache-padded head and tail, and Acquire/Release ordering. An existing crate (`rtrb` or `crossbeam`) may be used instead, with an ADR recording the choice.

### gateway

Axum WebSocket and REST order entry with validation and rate limiting, plus the market-data publisher. JSON is used for the UI and a compact binary encoding (bincode or postcard) for bots.

### bots

Market makers quote around a random-walk fair value and skew by inventory. Takers arrive as a Poisson process. A "whale" occasionally sweeps the book.

### web

A Next.js terminal. Canvas renders the depth chart and ladder at 60 fps; ECharts renders latency histograms.

## Messages

- Inbound: `NewOrder`, `Cancel`, `Amend`
- Outbound: `ExecReport` (`Ack`, `Fill`, `PartialFill`, `Cancelled`, `Rejected`), `Trade`, `BookSnapshot{seq}`, `BookDelta{seq}`

Every outbound message carries the engine sequence number, so clients can detect gaps and request a fresh snapshot.

## Design principles

| Problem | Approach |
|---|---|
| Fairness | Strict price-time priority; FIFO within a level; an amend that increases quantity loses priority |
| Speed | Single writer thread, no locks on the hot path, pre-allocated slab, integer arithmetic |
| Cross-thread handoff | SPSC ring buffers between gateway and engine |
| UI cannot absorb the full update rate | Conflation: latest L2 per level every 50 ms, trades batched |
| Honest latency numbers | HDR histogram reporting p50/p99/p99.9/max, with coordinated omission noted |
| Correctness | Replaying an input log yields byte-identical output |

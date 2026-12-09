# Gateway protocol

The gateway (`crates/gateway`) is the only way into the matching engine. It
takes orders over WebSocket and REST, returns execution reports to the owner of
each order, and publishes a sequenced market-data feed.

Prices are integer ticks and quantities integer lots (`i64`). Sides are
`"buy"` / `"sell"`.

## 1. Architecture

```text
WS / REST tasks --(bounded queue)--> bridge thread --[SPSC ring]--> engine thread
      ^                                 |      ^                          |
      |  exec reports (per connection)  |      +-------[SPSC ring]--------+
      +---------------------------------+
      ^  market data (broadcast)  <-- L2 mirror + feed sequencer (written by the bridge)
```

- The engine runs on its own thread (`engine::spawn`). Its rings are
  single-producer/single-consumer, so every connection hands validated requests
  to one bounded queue (`command_queue`, default 8192) read by the **bridge**
  thread. When that queue is full the request is rejected with `overloaded`
  (back-pressure goes to the client, never into the engine).
- The bridge owns both ends of the engine. It assigns engine order ids, keeps
  the order ownership map, checks that cancels/amends come from the order's
  owner, turns engine events into execution reports, maintains the L2 mirror
  book and stamps latency. All of this is single-threaded and lock-free; the
  only lock is the market-data mirror, taken once per batch of engine events.
- When nothing is in flight the bridge blocks on its queue (no idle CPU); while
  commands are in flight it spins, then yields, then sleeps briefly. Commands
  the full inbound ring refuses wait in an ordered backlog; no input is read
  until it has drained.
- The binary binds `127.0.0.1` by default; set `TICKFORGE_BIND` (the compose
  file sets `0.0.0.0`) and `TICKFORGE_PORT` (8080).

## 2. Endpoints

| Method | Path | Purpose |
|---|---|---|
| GET | `/health` | `{"status":"ok"}` (not rate limited) |
| POST | `/session` | New REST session: `201 {"token":"<64 hex>","idle_timeout_s":900}` |
| DELETE | `/session` | End the session (`Authorization` header); its orders are cancelled. `204` |
| POST | `/orders` | New order (body: `NewOrder` without `type`). Returns `{"reports":[...]}` |
| DELETE | `/orders/{order_id}` | Cancel. Returns `{"reports":[...]}` |
| PATCH | `/orders/{order_id}` | Amend (body `{"price": 101 or null, "qty": 5}`). Returns `{"reports":[...]}` |
| GET | `/book?depth=N` | L2 snapshot, `N` levels per side (default 20, max 10000) |
| GET | `/stats` | Throughput and latency (section 8) |
| GET (upgrade) | `/ws` | JSON WebSocket: order entry, exec reports, market data |
| GET (upgrade) | `/ws/bin` | Binary WebSocket (postcard): order entry and exec reports |

The three `/orders` endpoints require `Authorization: Bearer <token>` from
`POST /session`; without a valid token they return `401 unauthorized`. Tokens
are 256 bits from the OS random source. The session is the **owner** of the
orders placed with it: another token (or a WebSocket) cannot cancel or amend
them, and gets the same `404 unknown_order` as for an id that does not exist.
A session unused for `rest_session_idle` (15 min) expires; expiry and
`DELETE /session` cancel all its live orders.

Every route except `/health` counts against the caller IP's rate limit
(section 6): `429 rate_limited` when exceeded.

REST status codes for order requests (decided by the first report): `200`
processed, `422` rejected (validation, order cap or engine), `404` unknown or
not-owned order, `503` overloaded or shutting down, `504` engine did not answer
within `rest_timeout`, `400` malformed JSON, `413` body over `max_message_bytes`.

A REST response contains every report the request produced **about the order
it names** (for a crossing order: `ack` then `fill`/`partial_fill`s). Reports
produced later (a resting REST order filled by someone else's order) are not
delivered anywhere; use a WebSocket session to receive them.

## 3. Order entry

Client messages on `/ws` are JSON objects tagged by `"type"`:

```json
{"type":"new_order","client_order_id":1,"side":"buy","order_type":"limit","price":100,"qty":5}
{"type":"new_order","client_order_id":2,"side":"sell","order_type":"market","qty":3}
{"type":"cancel","order_id":17}
{"type":"amend","order_id":17,"price":101,"qty":4}
{"type":"subscribe","conflate_ms":50}
{"type":"unsubscribe"}
{"type":"snapshot"}
{"type":"ping"}
```

- `client_order_id` is the client's own id (`u64`), echoed on every report.
  The gateway assigns the engine `order_id` (unique, increasing) and returns it
  in the `ack`. Cancel and amend address orders by `order_id`.
- Validation (gateway side, before the engine): `qty > 0` and
  `qty <= max_order_qty` (default 1,000,000); limit orders need
  `0 < price <= max_price` (default 1,000,000,000); market orders must not carry
  a price. Amend: same rules for `qty` (the new **open** quantity) and for
  `price` when present (`null` keeps the price).
- Amend semantics are the engine's (see [Matching rules](#matching-rules)):
  reducing quantity at the same price keeps queue priority; increasing it or
  changing the price re-queues at the tail; a crossing new price matches
  immediately.
- **Cancel-on-disconnect** (default on, `cancel_on_disconnect`): when a
  WebSocket closes for any reason, all its live orders are cancelled. Each
  socket is its own owner; there is no session resume. Reports produced after
  the socket closed are discarded.
- An owner may have at most `max_open_orders` (1000) live orders, counting
  orders sent but not yet acknowledged; more are rejected with
  `too_many_orders`.

### Matching rules

This is the engine's written specification. Both books (`BaselineBook`,
`DenseBook`) implement it, and the naive reference engine used by the property
tests (`crates/engine/tests/reference/mod.rs`) is written from this section, not
from either book. Engine reject reasons map to the `reason` values above
(`NonPositiveQty` is `invalid_qty`, `UnknownId` is `unknown_order`, and so on).

**Validation.** A command is checked in this order; the first failing rule
rejects it with a single `Rejected` event and the book does not change:

1. *Id*: a new order whose id is already live is `DuplicateId`; a cancel or
   amend whose id is not live is `UnknownId`. Ids become free again as soon as
   their order leaves the book (filled or cancelled).
2. *Quantity* (the order quantity, or an amend's new open quantity): `<= 0` is
   `NonPositiveQty`, then `> max_qty` is `QtyTooLarge`.
3. *Price* (a limit price, or an amend's new price when one is given): `<= 0`
   is `NonPositivePrice`, then `> max_price` is `PriceOutOfRange`. Market
   orders and amends without a new price skip this rule.
4. *Level headroom* (limit orders and amends only): the total of the own-side
   level at the order's limit price, minus the order's own current size when an
   amend keeps its price, plus the **full** new quantity must fit in an `i64`;
   otherwise `QtyTooLarge`. The check is made up front against the full
   quantity, never against a post-match remainder, so a command is either
   rejected before anything happens or not at all: no partial trades are
   followed by a reject. (An order that would trade cannot see an own-side level
   at its limit price, since the book is never crossed, so this never refuses
   an order that would have traded.)

**Matching.** An accepted new order emits `Accepted`, then trades against the
opposite side by price-time priority: best price first (lowest ask, highest
bid), and within a price the earliest-queued order first. A limit order trades
while the opposite best price is at or better than its limit; a market order
trades at any price. Every trade prints at the **maker's** resting price with
the incoming order as aggressor. After each price level the incoming order
touches, one `BookDelta` reports that level's new total (`0` when it emptied).

**Remainders.** A limit remainder rests at the tail of its level, followed by a
`BookDelta` for that level. A market remainder never rests: it is cancelled
with `Cancelled { reason: NoLiquidity }`.

**Cancel.** Removes the order: `BookDelta` for its level, then `Cancelled {
reason: UserRequested, remaining }` with the open quantity.

**Amend at the same price** (no new price, or the current one). The new
quantity is the new open quantity.
- Lower than the open quantity: priority kept, `Amended { priority_kept: true }`
  then a `BookDelta`.
- Equal to the open quantity: a no-op that keeps priority and emits only
  `Amended { priority_kept: true }`, with no `BookDelta`.
- Higher: the order moves to the tail of its level, `Amended { priority_kept:
  false }` then a `BookDelta`.

**Amend to a new price.** `Amended { priority_kept: false }`, then the order
leaves its old level (`BookDelta`), then it behaves like a new limit order with
the new price and quantity and the same id: it matches as the aggressor if it
crosses, and any remainder rests at the tail of the new level.

### Execution reports

```json
{"type":"exec_report","kind":"partial_fill","order_id":17,"client_order_id":1,
 "side":"sell","price":100,"last_qty":4,"leaves_qty":6,"reason":null,"engine_seq":42}
```

| `kind` | When | `price` | `last_qty` | `leaves_qty` |
|---|---|---|---|---|
| `ack` | engine accepted a new order | limit price (`null` for market) | 0 | order qty |
| `partial_fill` | a trade, order still open | trade price | traded qty | open qty |
| `fill` | a trade that completes the order | trade price | traded qty | 0 |
| `cancelled` | user cancel, or market order out of liquidity | limit price | 0 | 0 |
| `rejected` | request refused, nothing changed | `null` | 0 | 0 |
| `amended` | amend applied | new price | 0 | new open qty |

`reason` is set on `cancelled` (`user_requested`, `no_liquidity`) and
`rejected` (`invalid_qty`, `invalid_price`, `missing_price`, `unexpected_price`,
`qty_too_large`, `price_out_of_range`, `unknown_order`, `too_many_orders`,
`overloaded`,
`shutting_down`, `duplicate_id`). `engine_seq` is the engine sequence number of
the command that produced the report (0 for gateway-local rejects). `order_id`
is `null` only on a new order rejected before an id was assigned.

Order of reports for one command follows the engine: `ack` first, then fills in
match order (the taker's and each maker's fill per trade), then a `cancelled`
for an unfilled market remainder. Both sides of a trade get a report.

## 4. Market data

Subscribe on `/ws` with `{"type":"subscribe"}` (raw) or
`{"type":"subscribe","conflate_ms":50}` (conflated). The first reply is always a
full `snapshot`; the stream follows it.

```json
{"type":"snapshot","seq":120,"engine_seq":77,"bids":[{"price":99,"qty":4}],"asks":[{"price":101,"qty":3}]}
{"type":"delta","seq":121,"engine_seq":78,"side":"sell","price":101,"qty":0}
{"type":"trade","seq":122,"engine_seq":79,"price":101,"qty":3,"aggressor":"buy"}
```

- **Feed sequence.** Every `delta` and `trade` carries `seq`, the feed sequence
  number: 1, 2, 3, ... with no holes, shared by all subscribers. A `delta` gives
  the new aggregate quantity of one level (`qty == 0` removes it). Within one
  engine command the feed preserves engine order: per maker level, its trades
  and then that level's delta, then the delta of any resting remainder.
- **Snapshot.** `seq` is the last feed sequence number already reflected in the
  book. Bids are best (highest) first, asks best (lowest) first. Every snapshot
  (socket or `GET /book`) has at most `snapshot_max_depth` (1000) levels per
  side; deltas for deeper levels still arrive, so a client's view beyond that
  depth is partial.
- **Snapshot rate.** Each socket may take `snapshot_rate_per_sec` (10)
  snapshots per second, burst `snapshot_burst` (20), counting subscribes.
  A `snapshot` request beyond that is not refused: it is coalesced with any
  other pending request and served as soon as the bucket refills. A
  `subscribe` beyond it gets `rate_limited`.
- **Consistency.** The mirror is updated and the message broadcast under one
  lock, and a subscriber's receiver is created under the same lock as its
  snapshot, so after a snapshot with `seq = S` the socket delivers exactly the
  messages `S+1, S+2, ...`.

### Client rules (raw stream)

1. Load the snapshot; set `last = snapshot.seq`.
2. For each `delta`/`trade` with `seq`:
   - `seq <= last`: ignore (stale, e.g. sent before a requested snapshot).
   - `seq == last + 1`: apply; `last = seq`.
   - `seq > last + 1`: **gap**. Send `{"type":"snapshot"}`, ignore every feed
     message until the snapshot arrives, then go to step 1.

A gap means messages were lost: either the client dropped them, or the server
skipped them because the client fell more than `md_buffer` (default 65,536)
messages behind. The server never re-sends old messages; recovery is always a
snapshot. On a subscribed socket a `snapshot` request also restarts the stream
right after the new snapshot.

### Conflation (opt-in, per subscription)

With `conflate_ms` (clamped to 10..10000) the socket receives, at most once per
interval and only if something changed:

```json
{"type":"conflated","from_seq":121,"seq":180,"engine_seq":95,
 "levels":[{"side":"buy","price":99,"qty":7},{"side":"sell","price":101,"qty":0}],
 "trades":[{"seq":122,"engine_seq":79,"price":101,"qty":3,"aggressor":"buy"}],
 "trades_omitted":0}
```

- Covers feed messages `from_seq..=seq`. `levels` has at most one entry per
  (side, price): its quantity at the end of the interval (`0` = removed).
  `trades` lists the interval's trades in order, at most
  `conflated_trade_cap` (512); the rest are counted in `trades_omitted`.
- Client rule: apply only if `from_seq == last + 1`, then `last = seq`;
  otherwise it is a gap: request a snapshot exactly as above. A conflated
  subscriber that falls behind the broadcast buffer drops its pending batch, so
  the next batch starts after the hole and shows the gap.
- Applying every conflated message in order yields the same book as applying
  every raw delta (tested).

`{"type":"unsubscribe"}` stops the stream (reply `{"type":"unsubscribed"}`).
Subscribing again on a subscribed socket replaces the subscription (e.g. raw ->
conflated) and starts with a new snapshot.

## 5. Binary encoding (`/ws/bin`)

Binary frames, each one [postcard](https://docs.rs/postcard) value:

- client -> server: `BinClientMsg = NewOrder(NewOrderReq) | Cancel(CancelReq) | Amend(AmendReq) | Ping`
- server -> client: `BinServerMsg = ExecReport(ExecReport) | Error(ErrorMsg) | Pong`

The payload structs are the same Rust types as the JSON ones
(`gateway::protocol`), so a Rust bot depends on the `gateway` crate for them.
An exec report typically encodes in under 32 bytes. **Parity is partial:** market data,
subscriptions and snapshots are JSON-only (`/ws`); a text frame on `/ws/bin`
gets `unsupported`.

## 6. Errors and hardening

Problems with a client message produce an error reply and the connection stays
open:

```json
{"type":"error","code":"malformed","message":"..."}
```

Codes: `malformed` (not JSON/postcard or unknown message), `too_large`,
`rate_limited`, `subscription_limit`, `connection_limit`, `unsupported`,
`shutting_down`. An invalid **order** gets a `rejected` exec report instead.

| Limit | Default | Behaviour |
|---|---|---|
| `max_message_bytes` | 4096 | larger WS message: `too_large` error, socket stays; larger REST body: 413 |
| `ws_hard_limit_bytes` | 1 MiB | larger WS frame/message: protocol error, that socket closes |
| `rate_per_sec` / `rate_burst` | 5000 / 10000 | per-connection token bucket over all client messages; excess gets `rate_limited` |
| `ip_rate_per_sec` / `ip_rate_burst` | 20000 / 40000 | per-IP token bucket shared by every WS message and REST request from that address; excess gets `rate_limited` / 429 |
| `max_connections` | 1024 | further upgrades get 503 `connection_limit` |
| `max_connections_per_ip` | 64 | further upgrades from that IP get 503 `connection_limit` |
| `max_md_subscribers` | 256 | further subscribes get `subscription_limit` |
| `max_open_orders` | 1000 | live orders per owner; more get `too_many_orders` |
| `max_rest_sessions` | 10000 | `POST /session` gets 503 |
| `write_timeout` | 5 s | a socket write that does not finish in time closes the socket |
| `session_queue` / `report_grace` | 8192 / 5 s | past 8192 unsent reports, a socket with no completed write for 5 s is closed (1008); past 64x8192 it is closed at once. A reading client is never closed by a burst |
| `ping_interval` / `idle_timeout` | 20 s / 60 s | the server pings; a socket silent (no frame, no pong) for 60 s is closed (1001) |
| `command_queue` | 8192 | full: orders rejected `overloaded` |

The client IP is the TCP peer address; forwarding headers are ignored. Every
write is raced against the session's kill signal, so a client that stops
reading is closed within `write_timeout` and frees its connection and
subscription slots.

## 7. Shutdown

On SIGTERM/Ctrl-C the gateway refuses new WebSocket upgrades and REST
sessions, then stops the bridge: commands already sent to the engine complete,
their reports are delivered and their market data published, queued commands
are rejected with `shutting_down`, and the engine thread is joined. Only then
does every socket flush its remaining reports and get a close frame
`1001 going away`; the HTTP server then finishes in-flight requests and exits.
Cancel-on-disconnect does not run during shutdown (the engine is gone).

## 8. Latency and `/stats`

```json
{"commands_total":1234,"orders_per_sec":812.0,
 "latency":{"count":1234,"p50_us":9.2,"p99_us":31.0,"p999_us":70.1,"max_us":220.4},
 "latency_window":{"count":610,"p50_us":8.9,"p99_us":28.4,"p999_us":61.0,"max_us":95.2},
 "latency_window_s":10,
 "feed_seq":4567,"engine_seq":1234,"connections":3,"md_subscribers":1}
```

- t0 is stamped when the gateway accepts a command (parsed, validated, about to
  be queued for the bridge); t1 is when the **last** engine event of that
  command arrived at the bridge (stamped per batch read off the outbound ring). The difference is recorded in an HDR histogram
  (`hdrhistogram`, 3 significant digits) and reported in microseconds as
  p50/p99/p99.9/max since start. It covers the command queue, both rings and
  matching, not the client's network path.
- `latency_window` has the same fields as `latency` but covers only the most
  recent completed window of `latency_window_s` seconds (10): two HDR
  histograms are swapped at each window boundary, and `count` is 0 when that
  window had no commands. `latency` stays cumulative since start, so one slow
  minute keeps showing in its p99.9 and max; use `latency_window` for a live view.
- `orders_per_sec` is commands sent to the engine per second over the last 1 s.
- **Coordinated omission.** t0 is taken when the gateway reads the request, so
  a stall in the gateway delays the reading of later requests instead of being
  counted as their latency, and a closed-loop client (send, wait, send) hides
  stalls the same way. These figures are service time under the offered load,
  not response time to an open-loop arrival schedule. The P5 load harness
  measures from intended send times to avoid this.

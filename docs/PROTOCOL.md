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
| POST | `/accounts` | New named account: `201 {"account_key":"<64 hex>","idle_timeout_s":1800}` |
| POST | `/session` | New REST session (optional body `{"account_key":"..."}`): `201 {"token":"<64 hex>","idle_timeout_s":900}` |
| DELETE | `/session` | End the session (`Authorization` header); its orders are cancelled. `204` |
| POST | `/orders` | New order (body: `NewOrder` without `type`, `stp` optional). Returns `{"reports":[...]}` |
| DELETE | `/orders/{order_id}` | Cancel. Returns `{"reports":[...]}` |
| PATCH | `/orders/{order_id}` | Amend (body `{"price": 101 or null, "qty": 5}`). Returns `{"reports":[...]}` |
| GET | `/book?depth=N` | L2 snapshot, `N` levels per side (default 20, max 10000) |
| GET | `/stats` | Throughput and latency (section 8) |
| GET (upgrade) | `/ws` (`?account_key=...` optional) | JSON WebSocket: order entry, exec reports, market data |
| GET (upgrade) | `/ws/bin` (`?account_key=...` optional) | Binary WebSocket (postcard): order entry and exec reports |

The three `/orders` endpoints require `Authorization: Bearer <token>` from
`POST /session`; without a valid token they return `401 unauthorized`. Tokens
are 256 bits from the OS random source. The session is the **owner** of the
orders placed with it: another token (or a WebSocket) cannot cancel or amend
them, and gets the same `404 unknown_order` as for an id that does not exist.
A session unused for `rest_session_idle` (15 min) expires; expiry and
`DELETE /session` cancel all its live orders.

### Accounts

Risk limits, positions and self-trade prevention are kept per **account**.
Orders still belong to the session that placed them (only it can cancel or
amend them, and cancel-on-disconnect is per session), but they trade on, and
count against, the session's account.

- `POST /accounts` creates a **named account** and returns its
  `account_key` (256 bits from the OS random source; treat it as a secret).
- A session binds to it when it starts: a WebSocket with
  `GET /ws?account_key=<key>` (or `/ws/bin?account_key=<key>`), a REST session
  with `POST /session` and body `{"account_key":"<key>"}`. Any number of
  sessions can bind to one account; they share its limits and position, and
  STP treats their orders as one account's. An unknown or expired key is
  refused: `401 unauthorized` (for a WebSocket, the upgrade fails).
- A named account lives on while sessions are bound to it, and expires after
  `account_idle` (30 min, `TICKFORGE_ACCOUNT_IDLE_S`) with none. Expiry
  cancels nothing by itself (its sessions' own cancel-on-disconnect already
  ran); its position is forgotten once its last order has left the book.
- A session that does not bind gets an **ephemeral account** of its own,
  which ends with the session (today's behaviour for clients that never call
  `/accounts`).
- `max_accounts_per_ip` (128, `TICKFORGE_MAX_ACCOUNTS_PER_IP`) caps the
  accounts per client IP: named accounts until they expire, plus the
  ephemeral accounts of live unbound sessions. Over the cap, `POST /accounts`,
  an unbound `POST /session` and an unbound WebSocket upgrade get
  `503 account_limit`. The default leaves room for one ephemeral account per
  socket of a full per-IP socket budget (64) plus REST sessions and named
  accounts. REST sessions are capped per IP as well
  (`max_rest_sessions_per_ip`, 64; `503 connection_limit`). A deleted or
  expired session is refused at once but keeps its place under both caps
  until the gateway has queued the cancel of its orders (normally at once).
- Accounts and sessions draw their ids from one counter, and an account id
  must fit the engine's 32-bit account id (self-trade prevention tells
  accounts apart by it). After about four billion ids, `POST /accounts` and
  unbound sessions get `503 account_limit` ("account ids exhausted") until
  the gateway restarts; existing accounts keep trading.

Self-service accounts cannot stop one person from opening up to the cap (and
more from several addresses), each with its own limits: the cap bounds how far
limits multiply, it does not tie an account to a person. A real venue gates
account creation behind onboarding and identity checks.

Every route except `/health` counts against the caller IP's rate limit after
the Origin check (section 6). Excess requests get `429 rate_limited`.

REST status codes for order requests (decided by the first report): `200`
processed, `422` rejected (validation, order cap, pre-trade risk or engine), `404` unknown or
not-owned order, `503` overloaded or shutting down, `504` engine did not answer
within `rest_timeout`, `400` malformed JSON, `413` body over `max_message_bytes`.

A REST response contains every report the request produced **about the order
it names** (for a crossing order: `ack` then `fill`/`partial_fill`s). Reports
produced later (a resting REST order filled by someone else's order) are not
delivered anywhere; use a WebSocket session to receive them.

### Browser origins

State-changing REST routes (`/accounts`, `/session`, and `/orders`)
require any supplied `Origin` to match the allow-list exactly. WebSocket
upgrades also accept an HTTP(S) Origin whose non-loopback IP literal matches
the request's `Host` header, ignoring case and port. This lets a terminal
loaded from `http://192.0.2.10:3000` connect to `ws://192.0.2.10:8080/ws`. A forbidden,
opaque, or repeated Origin gets 403 before the gateway allocates any account
or session. Origin rejections are logged at info level with a global
budget of one log per second and a burst of five. Native clients, including
the bots, may omit the header.

By default the web terminal is allowed at `http://localhost:3000`,
`http://127.0.0.1:3000`, and `http://[::1]:3000`. Set
`TICKFORGE_ALLOWED_ORIGINS` to add comma-separated HTTP(S) origins, with a
scheme, host and optional port. `TICKFORGE_WEB_PORT` adds the configured
terminal port for loopback. Loopback origins require an exact allow-list
entry, including the scheme and port. When `TICKFORGE_PUBLIC_WS` is an
absolute WebSocket URL with an IP literal or `localhost`, the gateway also
allows that host at both the public WS port and the web terminal port, using
HTTP for `ws:` and HTTPS for `wss:`.
A concrete `TICKFORGE_PUBLISH_IP` also allows the HTTP terminal at that IP
and terminal port. Set `TICKFORGE_ALLOWED_ORIGINS` explicitly for LAN and
other DNS hostnames, for example `TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000`.

## 3. Order entry

Client messages on `/ws` are JSON objects tagged by `"type"`:

```json
{"type":"new_order","client_order_id":1,"side":"buy","order_type":"limit","price":100,"qty":5}
{"type":"new_order","client_order_id":2,"side":"sell","order_type":"market","qty":3}
{"type":"new_order","client_order_id":3,"side":"buy","order_type":"limit","price":99,"qty":5,"stp":"cancel_oldest"}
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
- `stp` (optional) is the order's self-trade prevention mode: `none`,
  `cancel_newest`, `cancel_oldest` or `cancel_both`. Absent or `null` means the
  gateway's `default_stp`: `cancel_newest`, so same-account wash trades do not
  print unless an order asks for `none`. See
  [Self-trade prevention](#self-trade-prevention).

### Pre-trade risk

Every new order and amend passes the risk checks below after validation and
before it reaches the engine. A failing check rejects the request with the
reason shown, the order never reaches the engine (`engine_seq` 0, `order_id`
`null` for a new order) and nothing changes. Cancels are never checked.

The **account** is the session's account (see [Accounts](#accounts)): a named
account shared by every session bound to it, or the session's own ephemeral
account. Each limit is configurable through the environment; `0` disables it.

| Check | Reason | Default | Environment |
|---|---|---|---|
| Order size: `qty` (or an amend's new `qty`) `<= max_order_size` | `max_order_size` | 100,000 lots | `TICKFORGE_RISK_MAX_ORDER_SIZE` |
| Notional: `qty x price <= max_notional` (ticks x lots) | `max_notional` | 1,000,000,000 | `TICKFORGE_RISK_MAX_NOTIONAL` |
| Price band around the reference price | `price_band` | 500 bp, at least 50 ticks | `TICKFORGE_RISK_PRICE_BAND_BPS`, `TICKFORGE_RISK_PRICE_BAND_TICKS` |
| Position: long and short exposure `<= max_position` | `position_limit` | 100,000 lots | `TICKFORGE_RISK_MAX_POSITION` |

`TICKFORGE_STP_DEFAULT` sets `default_stp` (default `cancel_newest`). The
gateway refuses to start with a band that could round to zero width: when
either band setting is non-zero, `price_band_ticks` must be at least 1 (both
`0` disables the band). Checks run in the order size,
band, notional, position; the first failure is reported. `qty_too_large` (the
protocol cap `max_order_qty`, 1,000,000) is checked earlier and is not a risk
limit.

**Price band.** The anchor is the most recent eligible trade, falling back to
`TICKFORGE_RISK_REFERENCE_PRICE` (positive ticks up to `max_price`, unset by
default). The reference is the two-sided book's mid (rounded down), clamped
to one band on either side of the anchor when present. A one-sided or empty
book uses the anchor directly. A trade qualifies when it is between different
accounts, inside the band around the two-sided reference at the trade event,
and the book at that event still shows both bids and asks from accounts other
than the two that traded. A trade on an empty or one-sided book, or on a book
that only the two trading accounts quote, still executes but leaves the anchor
as it was (the previous trade anchor or the configured reference). The trade
anchor expires only on a one-sided or empty book, once
`TICKFORGE_RISK_REFERENCE_TRADE_TTL_S` seconds have elapsed since the later of
the trade and the moment the book stopped being two-sided (default `60`, `0`
disables the trade anchor). A two-sided book keeps its trade anchor through
quiet periods, and the clock restarts each time the book is two-sided again, so
a cancel and replace that leaves one side empty for a moment keeps the anchor.
Each band extends in either direction by the larger of `price_band_bps` of its
center and `price_band_ticks`, and order checks apply to the first quote on
either side. With no reference, limit prices skip the band and the market band
uses the best opposite price in the estimated sweep. A market order on a
one-sided book can therefore fill at an extreme price before the first eligible
trade or after the trade anchor expires when the opening reference is unset.

**Reference collar.** When `TICKFORGE_RISK_REFERENCE_PRICE` is set, the anchor
and the reference the band is centred on never leave the configured reference
price plus or minus `TICKFORGE_RISK_REFERENCE_COLLAR_BPS` basis points of it
(default `2000`, that is 20%; it must be an integer from 1 to 10,000, and
any other value is refused). The collar has no effect without a configured
reference price. It is a hard bound: however many qualifying trades happen,
limit prices and market sweeps beyond one band outside the collar are
rejected with `price_band`. Three or more cooperating accounts, one of them
quoting both sides, can still move the anchor, but only within the collar. If the market truly moves past the collar, or has drifted beyond
the configured band when the gateway opens with an empty book, the operator
must update `TICKFORGE_RISK_REFERENCE_PRICE` and restart the gateway to admit
quotes at the market price.

**Market orders.** A market order has no price, so the gateway estimates its
sweep on the book as of the last engine event it has processed: it walks the
opposite side until the order's quantity is covered (quantity beyond the
visible book is priced at the last visible level). With `cancel_oldest`
self-trade prevention the walk skips the account's own resting orders, which
the engine cancels instead of trading with. The order is rejected with
`price_band` if that walk would reach a level outside the band, and with
`max_notional` if the estimated cost (sum of level price x quantity taken)
exceeds the limit. With an empty opposite side the engine cancels the order
`no_liquidity`. The estimate does not see commands still queued in the engine
ahead of the order, so for market orders the band is a guard on the visible
book rather than a hard price limit; limit orders are checked exactly.

**Position.** Per account the gateway tracks the net position from fills
only, and the open quantity of every live order per side, counted from the
moment the order is sent to the engine (so unacknowledged and market orders
count) until it fills, is cancelled or is rejected:

- long exposure = position + open buy quantity
- short exposure = -position + open sell quantity

A buy is accepted only if long exposure + `qty <= max_position`, a sell only if
short exposure + `qty <= max_position`. So the limit covers the position plus
everything resting on the side that would grow it; orders that reduce the
position use the other side's room (a long account can always sell its
position down while its short exposure allows). A fill moves quantity from open
to position and never raises an exposure, which keeps the check exact although
some events are still on their way from the engine.

**Amends.** An amend that **raises** the quantity (above the open quantity
the gateway knows), at the same or a new price, is checked like a new order at
the resulting price: size, band, notional and position. The engine sets the
order's open quantity to the new `qty` whenever it applies the amend, possibly
after fills the gateway has not seen yet, so while such an amend is in flight
it counts `qty - 1` lots on top of the order's current open quantity (the
worst case) and is accepted only if that fits. An amend that **lowers** (or
keeps) the quantity is refused for position only while the exposure on its
side is already past the limit (a cancel is always accepted); if it moves the
price, the new price is checked against the band and the notional. It too
counts `qty - 1` lots until the engine has answered it. So a lowering amend
that races fills can take the exposure past the limit by at most the lots
filled in that window (fewer than the new `qty`); this is the price of always
letting an account at its limit cut size. The overrun does not add up: the
amend's hold, and then any overrun, count in the exposure, so once it is past
the limit no further amend on that side is accepted until the exposure is back
within the limit.

Amends of one order are checked one at a time. An amend that arrives while an
earlier amend of the same order is still in flight waits until the engine has
answered that one, and is then checked against the price and quantity it left
(the engine applies an amend without `price` at the order's current price).
Cancels and new orders do not wait, so a cancel sent after an amend can reach
the engine first. At most 64 amends can wait per order, 256 per owner over all
its orders and `command_queue` in the whole gateway; beyond that an amend is
rejected `overloaded`. Amends still waiting at shutdown are rejected
`shutting_down`, never sent.

An ephemeral account's state goes away with its session once its last order
has left the book; a named account keeps its position across reconnects and
sessions until it expires.

**Defaults and the demo bots.** Each bot creates one named account at
start and binds its order socket to it, re-binding the same key on reconnect;
market-data sockets stay unbound (about 10 accounts from one address, well
under the 128 cap). The defaults are far above what the demo bots
do: makers quote at most a few hundred lots per side within a few dozen ticks
of a 10,000-tick fair value, takers send up to 60 lots, and the whale's
3-5 level sweeps are a few thousand lots at most (well inside 5% of the
reference and the notional limit at that price). A whale sweep is a market
order, so the band applies to its estimated sweep; at the default 500 bp it
never binds for sweeps through the 3-5 best levels.

**Concurrency.** Checks, exposure bookkeeping and sending to the engine all
happen on the bridge thread, the single point where commands are ordered:
there is no gap between checking an order and sending it in which another
order could use the same room.

Rejects are counted per reason in the `tickforge.rejects` metric (attribute
`reason`) and in `/stats` (`rejects`, section 8).

### Self-trade prevention

Each new order may name a mode in `stp` (`none`, `cancel_newest`,
`cancel_oldest`, `cancel_both`); absent or `null` means `default_stp`
(`cancel_newest`). The gateway tags every order with its session's account, so
prevention applies between all orders of one account, across every session
bound to it. The
engine rule is under [Matching rules](#matching-rules) (**Self-trade
prevention**); an order removed by it gets a `cancelled` report with reason
`self_trade`, sent to its owner, and its open quantity stops counting toward
the position limit.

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

**Self-trade prevention.** A new order carries an `account` and an STP mode
(`stp`, `none` by default). When the next resting order it would trade with has
the same account and its mode is not `none`, the mode applies instead of the
trade. `stp: "cancel_newest"`: the incoming order stops and its remainder is
cancelled (`Cancelled { reason: SelfTrade }`, reported as `self_trade`), even
for a limit order; it never rests. `stp: "cancel_oldest"`: the resting order is
cancelled with its whole open quantity (`Cancelled { reason: SelfTrade }`, in
the place its trade would have been) and matching continues.
`stp: "cancel_both"`: the resting order is cancelled, then the incoming order
stops as for `cancel_newest`. Only the incoming order's mode counts. A resting
order keeps its account and mode, and they apply when an amend to a new price
makes it cross. Each level the incoming order changed gets its one `BookDelta`
after its trades and cancels. A level where it stopped at the very first order
is unchanged and gets none. The incoming order's own `SelfTrade` cancel is
always the last event of the command. A market order that runs out of
liquidity after `cancel_oldest` removals is still `NoLiquidity`. Ids freed by
these cancels can be reused. See ADR 0004.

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
| `cancelled` | user cancel, market order out of liquidity, or self-trade prevention | limit price | 0 | 0 |
| `rejected` | request refused, nothing changed | `null` | 0 | 0 |
| `amended` | amend applied | new price | 0 | new open qty |

`reason` is set on `cancelled` (`user_requested`, `no_liquidity`,
`self_trade`) and `rejected` (`invalid_qty`, `invalid_price`, `missing_price`,
`unexpected_price`, `qty_too_large`, `price_out_of_range`, `unknown_order`,
`too_many_orders`, `overloaded`, `shutting_down`, `duplicate_id`, and the
pre-trade risk reasons `max_order_size`, `max_notional`, `price_band`,
`position_limit`). `engine_seq` is the engine sequence number of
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

- client -> server: `BinClientMsg = NewOrder(NewOrderReq) | Cancel(CancelReq) | Amend(AmendReq) | Ping | NewOrderStp(NewOrderReq, StpMode)`
  (`NewOrder` uses `default_stp`; new variants are only ever appended, so
  existing variant indices do not change. The same holds for `Reason`.)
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
`rate_limited`, `subscription_limit`, `connection_limit`, `unauthorized`,
`unsupported`, `shutting_down`, `account_limit`. An invalid **order** gets a `rejected` exec report instead.

| Limit | Default | Behaviour |
|---|---|---|
| `max_message_bytes` | 4096 | larger WS message: `too_large` error, socket stays; larger REST body: 413 |
| `ws_hard_limit_bytes` | 16 KiB | larger inbound WS frame or reassembled message: protocol error, that socket closes |
| `rate_per_sec` / `rate_burst` | 5000 / 10000 | per-connection token bucket for WS text, binary, Ping and Pong |
| `ip_rate_per_sec` / `ip_rate_burst` | 20000 / 40000 | per-IP token bucket shared by WS text, binary, Ping, Pong and rate-limited HTTP routes. Excess HTTP requests get 429 |
| `ws_bytes_per_sec` / `ws_byte_burst` | 1 MiB/s / 2 MiB | inbound WS payload byte bucket per connection |
| `ip_ws_bytes_per_sec` / `ip_ws_byte_burst` | 4 MiB/s / 8 MiB | inbound WS payload byte bucket shared by sockets from one IP |
| `max_connections` | 1024 | further upgrades get 503 `connection_limit` |
| `max_connections_per_ip` | 64 | further upgrades from that IP get 503 `connection_limit` |
| `max_tcp_connections` | 4096 | open TCP connections across all IPs, including HTTP keep-alive and upgraded WebSockets. Excess sockets close at accept |
| `max_tcp_connections_per_ip` | 128 | open TCP connections per IP, including HTTP keep-alive and upgraded WebSockets; excess sockets close at accept |
| `http_header_timeout` | 5 s | HTTP/1 connection closes if a complete request header does not arrive in time, including between requests on a keep-alive connection |
| `http_body_timeout` | 5 s | REST endpoints that read a body return 408 and close if the complete body does not arrive in time |
| `max_md_subscribers` | 1024 | subscriptions across all IPs. Further subscribes get `subscription_limit` |
| `max_md_subscribers_per_ip` | 32 | subscriptions from one IP. Further subscribes get `subscription_limit` |
| `max_open_orders` | 1000 | live orders per owner; more get `too_many_orders` |
| `max_rest_sessions` | 10000 | `POST /session` gets 503 |
| `max_rest_sessions_per_ip` | 64 | `POST /session` from that IP gets 503 `connection_limit` |
| `max_accounts_per_ip` | 128 | named + live ephemeral accounts per IP; more get 503 `account_limit` |
| `write_timeout` | 5 s | a socket write that does not finish in time closes the socket |
| `session_queue` / `report_grace` | 8192 / 5 s | past 8192 unsent reports, a socket with no completed write for 5 s is closed (1008); past 64x8192 it is closed at once. A reading client is never closed by a burst |
| `ping_interval` / `idle_timeout` | 20 s / 60 s | the server pings; a socket silent (no frame, no pong) for 60 s is closed (1001) |
| `command_queue` | 8192 | full: orders rejected `overloaded` |

Each inbound text or binary message and each Ping or Pong costs one request
token and one byte token per payload byte, in both the connection and IP
budgets. On overrun the gateway restores any tokens taken for that message,
skips application handling and pauses socket reads until the budgets can
cover that cost (at least 10 ms). Execution
reports and market data can still go out during the pause. The first overrun
gets `rate_limited`. Further overruns within one second of resuming reads
extend the episode without another error reply. The fourth overrun in an
episode closes the socket with 1008. The gateway also closes with 1008 if
the cost cannot be met, such as a payload larger than the byte burst or a
depleted bucket with a zero refill rate.

The standalone gateway and Compose accept `TICKFORGE_MAX_TCP_CONNECTIONS`
and four byte-budget overrides in whole bytes or bytes per second
`TICKFORGE_WS_BYTES_PER_SEC`, `TICKFORGE_WS_BYTE_BURST`,
`TICKFORGE_IP_WS_BYTES_PER_SEC`, and `TICKFORGE_IP_WS_BYTE_BURST`. Use a
byte burst at least as large as the largest client payload you need to admit.
The terminal's compact JSON commands are under 128 bytes with the default
order limits. Each bot binary frame carries a single postcard command of
at most 35 bytes, including the optional STP mode.

Set `TICKFORGE_MAX_MD_SUBSCRIBERS` and `TICKFORGE_MAX_MD_SUBSCRIBERS_PER_IP`
to override the global and per-IP subscription caps in the standalone gateway
or Compose. Both take non-negative integers. An unset or empty value uses the
default, and zero disables market-data subscriptions. Each subscribed
socket holds one slot. Resubscribing keeps that slot. The nine Compose demo
bots use ten WebSockets, including one shared feed. Five terminal tabs bring
the total to 20 WebSockets and six subscriptions, within both per-IP caps
even when the gateway sees all connections from one address.

The client IP is the TCP peer address, with IPv4-mapped IPv6 addresses
counted as IPv4. The gateway ignores forwarding headers. Every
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

### Restart with a journal

With `TICKFORGE_JOURNAL_DIR` set (the Compose stack sets it), every command
the engine applies is journaled, and a restarted gateway, after a clean stop
or a crash, recovers the engine from the journal before it accepts
connections (ADR 0005). What a client sees:

- Sessions, REST tokens and accounts do not survive a restart: reconnect,
  create a new session and, for a named account, a new account key.
- Orders that were resting are cancelled at start-up, as cancel-on-disconnect
  would have cancelled them; no report is sent for them (their sessions are
  gone). The book starts empty.
- `engine_seq` continues above the last journaled command, and new
  `order_id`s are above every id issued before, so ids are never reused
  across restarts, even after several crashes in a row (each start reserves
  and records a block of ids, so ids jump by several thousand per restart).
  The guarantee covers process crashes; after power loss, or on the first
  restart after upgrading from a version without the reservation, it is
  best effort. After a crash (not a clean stop) the last few acknowledged
  commands may be missing from the journal; their `engine_seq` values are
  then issued again. The market-data feed `seq` starts again at 0: take a fresh
  snapshot after reconnecting, as after any gap.
- Durability is asynchronous: execution reports are sent before the command
  is written. A process crash can lose the commands the journal writer had
  not yet written (usually none); power loss can also lose the last few
  milliseconds (`TICKFORGE_JOURNAL_FSYNC_MS`, default 5).
- One gateway owns a journal directory at a time: a second gateway started
  on the same directory exits at start-up with an error saying the directory
  is in use.
- If the journal cannot be written (disk full, I/O error), new orders and
  amends are rejected with `shutting_down` until the gateway is restarted;
  cancels still work.

| Variable | Default | Meaning |
|---|---|---|
| `TICKFORGE_JOURNAL_DIR` | unset (no journal) | Directory of segments and snapshots |
| `TICKFORGE_JOURNAL_FSYNC_MS` | `5` | Longest time journaled commands stay unsynced |
| `TICKFORGE_JOURNAL_SNAPSHOT_EVERY` | `250000` | Commands between snapshots (bounds replay at start-up) |

## 8. Latency and `/stats`

```json
{"commands_total":1234,"orders_per_sec":812.0,
 "latency":{"count":1234,"p50_us":9.2,"p99_us":31.0,"p999_us":70.1,"max_us":220.4},
 "latency_window":{"count":610,"p50_us":8.9,"p99_us":28.4,"p999_us":61.0,"max_us":95.2},
 "latency_window_s":10,
 "feed_seq":4567,"engine_seq":1234,"connections":3,"md_subscribers":1,
 "rejects":{"invalid_qty":0,"max_order_size":2,"position_limit":1,"price_band":0,"...":0}}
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
- `journal_written_seq` (only with a journal) is the last engine command the
  input journal has handed to the operating system: a crash of the process
  does not lose it (ADR 0005). It is not ordered against `engine_seq`, which
  comes from the last market data update: after a restart it can report the
  recovered sequence before any new update, so the difference of the two is
  not the number of commands still in the journal ring.
- `rejects` counts rejected requests since start per reject reason (every
  reason is listed, zeros included): gateway validation, rate limits, order
  cap, pre-trade risk and engine rejects.
- **Coordinated omission.** t0 is taken when the gateway reads the request, so
  a stall in the gateway delays the reading of later requests instead of being
  counted as their latency, and a closed-loop client (send, wait, send) hides
  stalls the same way. These figures are service time under the offered load,
  not response time to an open-loop arrival schedule. The P5 load harness
  measures from intended send times to avoid this.

### `GET /latency`

The latency lab's live data, measured like `/stats` (t0 to t1, the same
service time, not open-loop response time). Polled once a second by the web
terminal's Latency page.

- `window` (the last completed `window_s` = 10 s) and `cumulative` (since
  start) are histograms: `count`, `min_us`, `mean_us`, `buckets` and
  `ladder`.
- `window_index` numbers `window` since the gateway started (0 until the
  first window completes). The next window has the next number; a jump of
  more than 1 means windows went by unreported. Numbers compare only within
  one `started_ms` (when the gateway process started, ms since the Unix
  epoch); a new value means the gateway restarted.
- `buckets` lists only non-empty buckets. They are log2 spaced,
  `buckets_per_octave` (5) per doubling: bucket `index` holds latencies from
  `lo_us = 2^(index/5)` ns to `hi_us = 2^((index+1)/5)` ns.
- `ladder` lists `p50`, `p90`, `p99`, `p99.9`, `p99.99` and `max`, each with
  its latency and the number of commands slower than it (`slower`). It is
  empty when `count` is 0.
- `series` holds one point per second (`t_ms` at its end, `count`, `p50_us`,
  `p99_us`, `p999_us`, `max_us`), oldest first, covering the last 120 s.
  Seconds without commands have `count` 0.
- `rings.inbound` and `rings.outbound` give each engine ring's `capacity`,
  its highest occupancy over the last whole second (`peak_1s`) and since start
  (`high_water`). Outbound occupancy is what the bridge sees when it polls.

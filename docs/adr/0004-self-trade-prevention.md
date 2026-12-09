# ADR 0004: Self-trade prevention in the matching engine

- Status: accepted
- Date: 2026-12-09

## Context

M3 asks for self-trade prevention (STP): an account must be able to stop its own incoming order from trading against its own resting orders. Wash trades distort the printed volume and the market data, and a market maker quoting both sides with an aggressive hedging flow trades with itself as soon as its quotes and its hedges cross.

Until now the engine did not know who owned an order. The gateway tracks owners, but it only sees the book through execution reports: it cannot know, before sending an order, which resting orders it will meet, in which order, at which prices. Whether a match is a self-match is only known at the moment the matcher picks the next maker.

## Decision

STP lives in the engine, inside the matching loop of both books, and is chosen per incoming order.

### API

- `AccountId(u32)`: the owner of an order. The engine attaches no meaning to the value beyond equality.
- `StpMode`: `None` (default), `CancelNewest`, `CancelOldest`, `CancelBoth`.
- `Command::NewOrder` gains `account: AccountId` and `stp: StpMode`. Both are `#[serde(default)]`, so serialised commands without them still parse. `Cancel` and `Amend` are unchanged: they act on an existing order, which keeps the account and mode it was entered with.
- `CancelReason::SelfTrade` is new. No event variant is added: every removal is an ordinary `Cancelled` event, so consumers that already release an order on `Cancelled` (the gateway's order table, risk exposure) need no new path.
- `Accepted` does not echo the account or the mode, so a stream without STP produces byte-identical events.

### Semantics

The rule is checked each time the matcher is about to trade the incoming order (the aggressor) against the maker at the front of the best opposite level:

- If the aggressor's mode is `None`, or the maker's account differs from the aggressor's, the trade happens as before.
- Otherwise the aggressor's mode applies **instead of** the trade:
  - `CancelNewest`: the aggressor stops. Its remainder is cancelled and never rests, even for a limit order with quantity left. The maker is untouched.
  - `CancelOldest`: the maker is cancelled with its whole open quantity, and matching continues with the next maker (same level, then the next levels as usual).
  - `CancelBoth`: the maker is cancelled, then the aggressor stops as for `CancelNewest`.

Only the aggressor's mode counts. A resting order's mode is stored with it and is used only when that order becomes an aggressor itself, that is, when an amend moves it to a crossing price. Its account is stored too and is what the aggressor is compared against. An amend at the same price never matches, so STP never applies to it.

STP is checked only while the aggressor has quantity left: an order filled exactly by the maker in front of its own order never reaches it and emits no STP event. Validation is unchanged and happens first: a rejected command never triggers STP.

Ids of orders removed by STP become free again, like any cancelled id.

### Event order

For one command the events are, in order:

1. `Accepted` (new order) or `Amended` followed by the old level's `BookDelta` (amend to a new price), as before.
2. For each level the aggressor reaches, best price first, one event per maker it meets, in queue order: `Trade`, or `Cancelled { id: maker, remaining: open qty, reason: SelfTrade }` in the place the trade would have been.
3. After each level, one `BookDelta` with the level's new total, **if the level changed**. A level where the aggressor stopped at the very first maker (`CancelNewest`, own order at the front) did not change and gets no `BookDelta`. Every other level the aggressor reaches loses quantity, by a trade or by a cancelled maker, and gets exactly one.
4. Then the aggressor's end, exactly one of:
   - `Cancelled { id: aggressor, remaining, reason: SelfTrade }` when STP stopped it (`CancelNewest`/`CancelBoth`); nothing rests and no own-side `BookDelta` follows;
   - the existing endings: the limit remainder rests (own-side `BookDelta`), the market remainder is `Cancelled { reason: NoLiquidity }` (also after `CancelOldest` removed makers and liquidity ran out), or nothing when it was filled.

So the aggressor's `SelfTrade` cancel is always the last event of its command, and a maker's `SelfTrade` cancel is always followed, before the next level is touched, by its level's `BookDelta`. An L2 book rebuilt from `BookDelta` events alone stays exact.

### Encoding

- Output hash: `CancelReason::SelfTrade` encodes as reason byte `2` in `Cancelled`. No other event encoding changes, so the pinned 1M-command determinism hash `0x9b98f41b573bc4c5` (account `0`, mode `None` everywhere) is unchanged.
- Command log: a `NewOrder` with account `0` and mode `None` is still written as tag `0`, byte for byte as before. Any other `NewOrder` is written as tag `3`: the tag `0` body followed by `account:u32 stp:u8` (`0` none, `1` cancel newest, `2` cancel oldest, `3` cancel both). The log magic stays `TFCMDv1`: every old log reads unchanged; a log with tag `3` commands is refused by older readers with "bad command tag".
- `CommandGen::with_self_trade(n)` spreads generated orders over `n` accounts with random modes; without it the generator draws no extra random numbers, so the default stream is unchanged. Its 1M-command output hash is pinned as well (`0xcdc88bd334aab686`).

### Performance

`DenseBook` nodes keep their size: `account` (4 bytes) and `stp` (1 byte) fill padding, and a test pins `size_of::<Node>() == 40`. The dense matching loop is generic over a `const STP: bool` and picked once per command, so with mode `None` the self-trade check and the per-level change tracking compile away and the loop is the one from ADR 0003. The cancel paths reuse the slab release and id-index removal of ordinary fills, so the dense book still allocates nothing on the hot path (tested with a self-trade stream too).

Criterion, dense book, before and after, four alternating rounds on the same machine (median per 1,000-command batch): `match` 21.9 µs before, 21.0 µs after; `add` 16.9 / 17.4 µs; `cancel` 15.8 / 14.4 µs; `replay` (100k commands) 2.01 / 2.05 ms. All differences are inside the run-to-run spread (about ±10% on this machine).

## Consequences

- Both books and the naive reference engine implement the same rules; the property tests draw accounts from a set of three and every mode, so self-matches are frequent (makers cancelled, aggressors stopped, amends that cross into own orders, and matching that continues past a cancelled maker are all asserted to occur). `tests/self_trade.rs` pins the event order of each mode.
- The gateway must pass an account for STP to have any effect; with account `0` and mode `None` behaviour is exactly as before. It maps `CancelReason::SelfTrade` to its own `self_trade` report reason.
- A resting order's mode is fixed at entry. Changing it means cancelling and re-entering, as on most venues.
- STP is per account, not per firm or per trader group. A hierarchy (several accounts that must not trade with each other) would need a group id in the node; the 40-byte node has 2 bytes of padding left, so that would be a deliberate layout change.

## Alternatives

- **STP in the gateway.** The gateway could refuse an order that would cross its owner's resting orders. It would have to simulate matching against a book it only sees through reports, racing other sessions' orders already in the engine's queue. It could only refuse the whole order (or cancel the owner's resting orders first, which is a separate command with its own sequence number and lets other orders slip in between). It cannot express "trade with the two makers ahead of my own order, then stop", and its answer could differ from the engine's on replay. In the engine the check is exact, atomic with the match, deterministic, and replayed by the same log.
- **A separate `SelfTradePrevented` event.** Clearer to read, but every consumer would need a second path to release an order, and the L2/report logic would have to treat it like a cancel anyway. `Cancelled` with a reason carries the same information.
- **The maker's mode decides, or the stricter of both.** Some venues let the resting order decide. Using the aggressor's mode keeps the rule local to the command being processed: a client knows what its own order will do without knowing how others' orders were entered. The resting order's mode still applies when it becomes the aggressor through an amend.
- **`AccountId(u64)`.** Grows the dense node from 40 to 48 bytes, about 20% more cache traffic per level walk, for an id space nobody needs in one book.
- **Emit a `BookDelta` for every level touched, even unchanged.** Simpler to state, but it emits an event that says nothing; the existing rules already avoid no-op deltas (an equal-quantity amend emits none).

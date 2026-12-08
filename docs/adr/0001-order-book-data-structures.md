# ADR 0001: Order book data structures

- Status: accepted
- Date: 2026-12-08

## Context

The matching engine needs a per-symbol order book with price levels, FIFO queues inside each level (price-time priority), best-price lookup, ordered depth snapshots, and cancel or amend by order id. The engine must be deterministic: the same input sequence always yields the same output sequence. Prices and quantities must never suffer rounding, and hostile or buggy input must not be able to overflow arithmetic or corrupt the book.

P1 needs a correct, easy-to-verify baseline. The performance work comes later (P5), and it should be measured against a clean reference rather than against an already-tuned design.

## Decision

Baseline (P1, implemented):

- One `BTreeMap` per side, keyed by price. Iteration order gives the best price and ordered depth for free, and it is deterministic (no hashing involved in matching order).
- Each price level holds a FIFO queue (`VecDeque`) of resting orders plus a running total quantity.
- A `HashMap` from order id to (side, price) locates an order for cancel and amend. Inside a level the order is found with a linear scan of the queue.
- Price, quantity and order id are integer newtypes: `Price(i64)` in ticks, `Qty(i64)` in lots, `OrderId(u64)`. Floats are never used anywhere in the engine.
- Limits are configurable (`Limits { max_qty, max_price }`, both defaulting to 1e12) and checked on new orders and amends before the book changes. Violations produce `QtyTooLarge` or `PriceOutOfRange` rejects. `Qty` has no `+` or `+=`, only `checked_add`; level totals and the invariant checker use it, so a level total that would overflow is rejected instead of wrapping.
- `check_invariants()` (level totals equal the sum of orders, no empty levels, index consistent with the book) runs after every command in debug builds.

Planned optimised variant (P5): a dense array indexed by tick offset around the mid price with a best-price pointer, and a slab of order nodes linked by an intrusive doubly linked list per level. This gives O(1) cancel by id and removes allocation from the hot path. It will be benchmarked against the baseline, and the baseline stays in the repository as the reference model for differential tests.

## Consequences

- The baseline is simple, obviously correct, and cheap to reason about; it doubles as the oracle for the optimised book.
- Integer ticks and lots make results exact and replay hashes stable across machines.
- Cancel and amend are O(n) in the queue length of one level, and the book still allocates in `BTreeMap` and `HashMap`. These are known costs, accepted until P5.
- Rejecting out-of-range input up front means the matching loop can stay free of overflow handling.
- The optimised variant must produce byte-identical event streams; the determinism and differential tests enforce that.

## Alternatives

- Sorted `Vec` per side: cheap best-price access but O(n) insertion of new levels.
- Dense array and slab from the start: faster, but harder to verify and it hides the baseline numbers the benchmarks are meant to report.
- Floating-point prices: rejected because of rounding and non-reproducible comparisons.
- Saturating or wrapping arithmetic instead of checked arithmetic: would hide overflow and silently corrupt totals.

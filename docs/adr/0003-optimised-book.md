# ADR 0003: Optimised order book (dense levels, slab nodes)

- Status: accepted
- Date: 2026-12-09

## Context

ADR 0001 shipped a readable baseline book: a `BTreeMap<Price, Level>` per side, a `VecDeque` queue per level and a `HashMap<OrderId, (Side, Price)>` index. It is correct and serves as the reference model, but it costs more than it needs to on the hot path:

- every level lookup is a B-tree walk, and creating or removing a level allocates or frees a tree node;
- cancel and amend find the order with a linear scan of its level's queue;
- the id index uses SipHash and grows on demand;
- the engine allocates while it runs, which shows up as tail latency.

P5 asks for an optimised book with exactly the same behaviour, measured against the baseline, with no allocation on the hot path after warm-up.

## Decision

Add `DenseBook` next to the baseline (renamed `BaselineBook`). Both implement the `Book` trait (`with_limits`, `process`, `best_bid`/`best_ask`, `depth`, `order`, `queue`, `order_count`, `check_invariants`). The runtime is generic over it (`Engine<B>`, `spawn_with::<B>(config)`); `spawn`, `Engine::new` and the `OrderBook` alias use `DenseBook`, which is now the runtime default. The gateway keeps calling `spawn` and needs no change.

### Layout

- **Dense level array.** Per side, a boxed slice of `Level { head, tail, count, total }` (24 bytes) covering `window_ticks` prices (default 2048, a power of two), indexed by `price - base`. A level is found with one subtraction and one bounds check.
- **Occupancy bitmap.** One bit per slot (32 words per side). When the best level empties, the next best is found a word at a time with `leading_zeros`/`trailing_zeros` instead of walking empty slots.
- **Best-price pointers.** `best: Option<Price>` per side, set when a better level is created, and moved on (bitmap scan plus the fallback map's first key) only when the best level empties.
- **Slab of order nodes.** All resting orders are `Node { id, qty, price, prev, next, side }` in one `Vec<Node>` with an intrusive free list (freed slots are reused last-in first-out, so the working set stays compact). Each level is a doubly linked list threaded through the slab by `u32` index, so append, unlink (cancel, amend) and pop (fill) are O(1) and never allocate. A node records its side and price, so a cancel needs no search.
- **Id index.** `FxHashMap<OrderId, u32>` from id to slab slot, pre-sized (`order_capacity`, default 4096). The hash map's iteration order never reaches the output.

Matching walks the opposite side from the best pointer, fills from the head of the level's list, emits the same `Trade` and `BookDelta` events in the same order as the baseline, and releases filled nodes back to the slab.

### Prices outside the window: fallback plus re-centre

- A level whose price lies outside the window lives in a per-side `BTreeMap<Price, Level>` fallback. Only the 24-byte level header lives there; its orders are still slab nodes, so all list operations are unchanged and an order never moves when its level does.
- When a new level is about to be created outside the window, the book looks at the touch (the mid of best bid and best ask, or the one best that exists, or the incoming price on an empty book). If the touch is still in the middle half of the window, the order is simply far from the market and goes to the fallback. If the touch has left the middle half, the window is re-centred on the touch: occupied dense levels move to the fallback map, and fallback levels that fall inside the new window move into the array. Cost is O(occupied levels · log), not O(window), and prices never change, so best pointers stay valid.
- The hysteresis (a quarter window, 512 ticks by default, on either side) keeps re-centres rare: on the 1M-command seeded stream the default window is centred once (on the first order) and never moves again; with a deliberately tiny 64-tick window it still re-centres hundreds of times and gives identical output.
- Re-centres are rate limited. A client can make the touch jump on purpose (rest a far stub quote, cancel the only near level, add an out-of-window level, put the near level back) and, without a limit, force a re-centre every two commands; at 1,000 occupied levels that cost about 70x the baseline per command. After a re-centre that moved `m` level headers, the next one is allowed only `max(64, 8m)` commands later; in between, new out-of-window levels use the fallback map, which costs what the baseline pays. The re-centre itself touches the fallback map only for the levels that enter or leave the array (no map rebuild), so its amortised cost is a few nanoseconds per command. `tests/dense_recentre_cost.rs` (release only) asserts the dense book stays within 3x the baseline on that adversarial stream (median of 7 runs); measured it is 0.6-0.9x.
- The base is clamped to `0..=i64::MAX - window`. Prices that reach the book are positive, so `price - base` cannot overflow, and the window end `base + window` cannot overflow either, even with `Limits { max_price: i64::MAX }` (`tests/dense_extreme_prices.rs`). `DenseConfig::window_ticks` is clamped to `64..=2^24` before rounding up to a power of two.

### Proving identical behaviour

- `tests/determinism.rs`: the 1M-command seeded replay stream (release) runs through `BaselineBook`, `DenseBook` and a 64-tick-window `DenseBook`; every command's events are compared, and all three output hashes equal the pinned `0x9b98f41b573bc4c5` from P2. The threaded runtime runs with both books too.
- `tests/dense_differential.rs` fuzzes dense against baseline (windows from 4 to 2048 ticks, drifting, oscillating and floor-hugging prices, edge-biased amends, mass cancels): no divergence over 32M commands.
- `tests/matching.rs` and `tests/edge_cases.rs` include one shared suite body three times: baseline, dense, and dense with a 64-tick window (so the fallback and re-centre paths see every scenario, including the random differential against the naive reference model).
- `tests/no_alloc.rs`: a counting global allocator shows 0 allocations for `DenseBook` over 400k commands after a 100k warm-up (the baseline makes about 42k over the same stretch).
- `check_invariants` additionally verifies the layout: bitmap matches the slots, fallback levels lie outside the window, cached best prices are the true best, list links, node side and price, and slab live count equals the index. Debug builds run it after every command (without the full window scan, which tests call explicitly).

## Measured gains

Ryzen 5 7600 (6 cores / 12 threads), Windows 11, rustc 1.99.1, release build with thin LTO. The machine was not idle while measuring (a desktop with other applications running), so absolute numbers are noisy; the ratios held across runs.

Criterion, `cargo bench -p engine` (median throughput, commands per second). Micro benches time batches of 1,000 commands against a warm book with 2,000 resting orders over 50 levels a side:

| Bench | Baseline | Dense | Gain |
|---|---|---|---|
| add (passive limit) | 12.6M/s | 34.7M/s | 2.8x |
| cancel (scattered queue positions) | 11.9M/s | 42.2M/s | 3.5x |
| match (market order, 1-2 fills) | 17.2M/s | 20.5M/s | 1.2x |
| replay (100k seeded commands, fresh book) | 12.4M/s | 30.2M/s | 2.4x |

Load harness through the threaded runtime, `scripts/loadtest.sh` (full table and machine spec in `docs/benchmarks/results.md`):

| Book | Mode | Idle | Commands | Orders/s | p50 (us) | p99 (us) | p99.9 (us) | Max (us) |
|---|---|---|---|---|---|---|---|---|
| baseline | closed (window 1024) | busy-spin | 1000000 | 14.62M | 68.22 | 107.33 | 147.20 | 166.01 |
| dense | closed (window 1024) | busy-spin | 1000000 | 19.51M | 0.60 | 57.92 | 552.96 | 710.65 |
| baseline | open (1.0M/s target) | spin 1024 then park | 1000000 | 1.00M | 0.70 | 687.62 | 3276.80 | 4194.30 |
| dense | open (1.0M/s target) | spin 1024 then park | 1000000 | 1.00M | 0.60 | 813.05 | 2996.22 | 3960.83 |
| baseline | open (1.0M/s target) | busy-spin | 1000000 | 1.00M | 0.90 | 1262.59 | 2904.06 | 3627.01 |
| dense | open (1.0M/s target) | busy-spin | 1000000 | 1.00M | 0.60 | 910.85 | 3186.69 | 3923.97 |

Through the runtime the rings and the reader thread take a share of each command, so the end-to-end gain at saturation (1.3x to 1.55x across runs) is smaller than the book-only replay gain. The closed-loop rows busy-spin; the open-loop rows run the runtime default idle strategy (spin, then park; ADR 0002) and busy-spin. At a 1M/s offered load both books sit far below saturation; the open-loop p50 is the same and the tails are dominated by OS scheduling on an unpinned, busy desktop rather than by the book. Match gains least because both books spend most of that path emitting events; the dense book wins mainly on level lookup, cancel and amend, and the absence of allocation.

## Consequences

- Cancel and amend are O(1) instead of a queue scan; best-price access and level lookup are O(1) inside the window.
- The hot path does not allocate after warm-up while prices stay inside the window; the slab and index only grow past their pre-sized capacity, amortised.
- Memory is fixed per book: 2 × 2048 × 24 bytes of levels plus the slab and index, independent of activity. Multi-symbol sharding (M8) will want a smaller window or lazily allocated arrays per symbol.
- Orders far from the market, markets that gap by more than a quarter window, and levels created during a re-centre cooldown pay `BTreeMap` cost (and an allocation) for those levels, never incorrect results. A re-centre is O(moved levels · log fallback size) and rate limited.
- The book has more moving parts (links, bitmap, fallback, re-centre). The baseline stays as the oracle, and the differential tests and the extended invariant checker are what make that complexity acceptable.

## Alternatives

- Only optimise the baseline (`FxHashMap` index, `slab` crate behind the `VecDeque`): cheaper cancel, but still B-tree level access and allocation when levels come and go.
- Dense array over the whole `Limits` price range: no fallback logic, but 1e12 ticks cannot be allocated; a window is required for any realistic price range.
- Ring-buffer (wrapping) window that slides with the market instead of a re-centre: no level moves, but every lookup needs a modulo plus a range check against a moving origin, and gaps larger than the window still need a fallback. The re-centre with hysteresis is simpler and rare in practice.
- Separate allocations per order (`Box` nodes) or the `slab` crate: the own slab is a few lines, keeps `u32` links (half the size of pointers) and lets nodes carry their own free-list link.

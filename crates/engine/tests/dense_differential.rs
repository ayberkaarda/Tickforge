//! Differential fuzzing of `DenseBook` against `BaselineBook`, aimed at the
//! paths a realistic replay stream rarely reaches: prices on and just past the
//! dense window edges, tiny windows, mids that oscillate across the re-centre
//! threshold, books whose touch sits in the fallback map, mass cancels, amends
//! that move an order across the window boundary, and slab slot reuse.
//!
//! Every command is applied to both books; the events must be identical and
//! both books must pass `check_invariants` after every command. Best prices,
//! order counts, single orders, queues and the full depth are compared as well.
//!
//! Debug builds run a short sweep; release builds (`cargo test -p engine
//! --release --test dense_differential`) run many more seeds and commands.
//! `DENSE_FUZZ_SEEDS` and `DENSE_FUZZ_COMMANDS` override the sweep size.

use engine::replay::SplitMix64;
use engine::{
    AccountId, BaselineBook, Command, DenseBook, DenseConfig, Event, Limits, OrderId, OrderKind,
    Price, Qty, Side, StpMode,
};

const DEFAULT_SEEDS: u64 = if cfg!(debug_assertions) { 6 } else { 200 };
const DEFAULT_COMMANDS: usize = if cfg!(debug_assertions) {
    1_500
} else {
    20_000
};

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// How the generator picks the market's centre over time.
#[derive(Debug, Clone, Copy)]
enum MidMode {
    /// Small random walk with rare large gaps.
    Walk,
    /// Alternates between two centres half a window plus a bit apart, so the
    /// touch keeps leaving the middle half of the window.
    Oscillate,
    /// Hugs the lowest prices, where the window base is clamped at zero.
    Floor,
}

struct Gen {
    rng: SplitMix64,
    mode: MidMode,
    mid: i64,
    /// Second centre for `Oscillate`.
    alt: i64,
    next_id: u64,
    /// Ids believed live (fills are not tracked, so some are stale).
    live: Vec<u64>,
    /// Recently retired ids, for id reuse after cancel or fill.
    retired: Vec<u64>,
}

impl Gen {
    fn new(seed: u64, window: i64, mode: MidMode) -> Self {
        let mut rng = SplitMix64::new(seed);
        let mid = match mode {
            MidMode::Floor => rng.range_i64(1, window),
            _ => rng.range_i64(5 * window, 50 * window),
        };
        let gap = window / 2 + rng.range_i64(-2, 2) + window / 4 * rng.range_i64(0, 2);
        Self {
            rng,
            mode,
            mid,
            alt: mid + gap.max(1),
            next_id: 1,
            live: Vec::new(),
            retired: Vec::new(),
        }
    }

    fn fresh_id(&mut self) -> u64 {
        // Occasionally reuse an id that was cancelled or traded away.
        if !self.retired.is_empty() && self.rng.chance(80) {
            let i = self.rng.below(self.retired.len() as u64) as usize;
            return self.retired.swap_remove(i);
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn some_live(&mut self) -> Option<u64> {
        if self.live.is_empty() {
            return None;
        }
        let i = self.rng.below(self.live.len() as u64) as usize;
        Some(self.live[i])
    }

    fn drop_live(&mut self, id: u64) {
        if let Some(i) = self.live.iter().position(|&x| x == id) {
            self.live.swap_remove(i);
            if self.retired.len() < 64 {
                self.retired.push(id);
            }
        }
    }

    fn step_mid(&mut self, window: i64) {
        match self.mode {
            MidMode::Walk => {
                if self.rng.chance(15) {
                    // Gap by up to two windows.
                    self.mid += self.rng.range_i64(-2 * window, 2 * window);
                } else {
                    self.mid += self.rng.range_i64(-3, 3);
                }
            }
            MidMode::Oscillate => {
                if self.rng.chance(60) {
                    std::mem::swap(&mut self.mid, &mut self.alt);
                } else {
                    self.mid += self.rng.range_i64(-1, 1);
                }
            }
            MidMode::Floor => {
                self.mid += self.rng.range_i64(-4, 4);
                if self.rng.chance(10) {
                    self.mid = self.rng.range_i64(1, 2 * window);
                }
            }
        }
        self.mid = self.mid.max(1);
    }

    /// A price biased towards the dense window's edges and re-centre thresholds.
    fn price(&mut self, side: Side, book: &DenseBook) -> i64 {
        let (base, len) = book.window();
        let (base, len) = (base.0, len as i64);
        let p = match self.rng.below(12) {
            0 => base - 1,
            1 => base,
            2 => base + len - 1,
            3 => base + len,
            4 => base + len / 4 + self.rng.range_i64(-1, 0),
            5 => base + 3 * len / 4 + self.rng.range_i64(-1, 0),
            6 => base + self.rng.range_i64(-3, 3),
            7 => base + len + self.rng.range_i64(-3, 3),
            8 => self.mid + self.rng.range_i64(-3 * len, 3 * len),
            9 => self.rng.range_i64(1, 3),
            // Passive around the mid on the order's own side.
            _ => match side {
                Side::Buy => self.mid - self.rng.range_i64(0, 6),
                Side::Sell => self.mid + self.rng.range_i64(0, 6),
            },
        };
        p.max(1)
    }

    fn next(&mut self, book: &DenseBook) -> Vec<Command> {
        let window = book.window().1 as i64;
        self.step_mid(window);
        let side = if self.rng.chance(500) {
            Side::Buy
        } else {
            Side::Sell
        };
        let qty = |rng: &mut SplitMix64| {
            if rng.chance(20) {
                rng.range_i64(-1, 0)
            } else {
                rng.range_i64(1, 9)
            }
        };
        let roll = self.rng.below(1000);
        match roll {
            // Limit orders.
            0..=449 => {
                let id = self.fresh_id();
                let price = self.price(side, book);
                let q = qty(&mut self.rng);
                self.live.push(id);
                vec![Command::NewOrder {
                    id: OrderId(id),
                    side,
                    kind: OrderKind::Limit {
                        price: Price(price),
                    },
                    qty: Qty(q),
                    account: AccountId(0),
                    stp: StpMode::None,
                }]
            }
            // Market orders, sometimes large enough to sweep a side.
            450..=519 => {
                let id = self.fresh_id();
                let q = if self.rng.chance(100) {
                    1_000_000
                } else {
                    qty(&mut self.rng)
                };
                self.retired.push(id);
                vec![Command::NewOrder {
                    id: OrderId(id),
                    side,
                    kind: OrderKind::Market,
                    qty: Qty(q),
                    account: AccountId(0),
                    stp: StpMode::None,
                }]
            }
            // Cancels, including unknown and stale ids.
            520..=739 => {
                let id = match self.some_live() {
                    Some(id) if !self.rng.chance(50) => id,
                    _ => self.rng.range_i64(1, self.next_id as i64 + 5) as u64,
                };
                self.drop_live(id);
                vec![Command::Cancel { id: OrderId(id) }]
            }
            // Amends: same price, new price at a window edge, qty up or down.
            740..=949 => {
                let Some(id) = self.some_live() else {
                    return Vec::new();
                };
                let new_price = match self.rng.below(4) {
                    0 => None,
                    1 => book.order(OrderId(id)).map(|o| o.price),
                    _ => {
                        let s = book.order(OrderId(id)).map_or(side, |o| o.side);
                        Some(Price(self.price(s, book)))
                    }
                };
                vec![Command::Amend {
                    id: OrderId(id),
                    new_price,
                    new_qty: Qty(qty(&mut self.rng)),
                }]
            }
            // Mass cancel: all believed-live ids, or one side, in either order.
            950..=979 => {
                let mut ids: Vec<u64> = self.live.clone();
                if self.rng.chance(500) {
                    ids.reverse();
                }
                let only = match self.rng.below(3) {
                    0 => Some(Side::Buy),
                    1 => Some(Side::Sell),
                    _ => None,
                };
                let ids: Vec<u64> = ids
                    .into_iter()
                    .filter(|&id| {
                        only.is_none_or(|s| book.order(OrderId(id)).is_none_or(|o| o.side == s))
                    })
                    .collect();
                for &id in &ids {
                    self.drop_live(id);
                }
                ids.into_iter()
                    .map(|id| Command::Cancel { id: OrderId(id) })
                    .collect()
            }
            // Cancel the whole best level of one side (empties the touch).
            _ => {
                let Some(best) = (match side {
                    Side::Buy => book.best_bid(),
                    Side::Sell => book.best_ask(),
                }) else {
                    return Vec::new();
                };
                let ids: Vec<u64> = book
                    .queue(side, best.price)
                    .iter()
                    .map(|o| o.id.0)
                    .collect();
                for &id in &ids {
                    self.drop_live(id);
                }
                ids.into_iter()
                    .map(|id| Command::Cancel { id: OrderId(id) })
                    .collect()
            }
        }
    }
}

fn compare(
    n: usize,
    cmd: &Command,
    dense: &DenseBook,
    base: &BaselineBook,
    rng: &mut SplitMix64,
    full: bool,
) {
    let ctx = || format!("command {n}: {cmd:?}\n{dense:?}");
    if let Err(e) = dense.check_invariants() {
        panic!("dense invariant: {e}; {}", ctx());
    }
    if let Err(e) = base.check_invariants() {
        panic!("baseline invariant: {e}; {}", ctx());
    }
    assert_eq!(dense.best_bid(), base.best_bid(), "best bid; {}", ctx());
    assert_eq!(dense.best_ask(), base.best_ask(), "best ask; {}", ctx());
    assert_eq!(dense.order_count(), base.order_count(), "count; {}", ctx());
    let probe = OrderId(rng.below(64) + 1);
    assert_eq!(dense.order(probe), base.order(probe), "order; {}", ctx());
    if full {
        let depth = base.depth(usize::MAX);
        assert_eq!(dense.depth(usize::MAX), depth, "depth; {}", ctx());
        for (side, levels) in [(Side::Buy, &depth.bids), (Side::Sell, &depth.asks)] {
            for level in levels.iter().take(4).chain(levels.iter().rev().take(2)) {
                assert_eq!(
                    dense.queue(side, level.price),
                    base.queue(side, level.price),
                    "queue {side:?} {}; {}",
                    level.price.0,
                    ctx()
                );
            }
        }
        for k in [1, 2, 5] {
            assert_eq!(dense.depth(k), base.depth(k), "depth({k}); {}", ctx());
        }
    }
}

/// Coverage counters of one sweep.
#[derive(Debug, Default)]
struct Stats {
    recentres: u64,
    /// Commands after which a best price lay outside the dense window.
    far_touch: u64,
    /// Commands after which the fallback map held at least one level.
    with_far: u64,
}

/// Runs one seed and adds its coverage to `stats`.
fn run_seed(
    seed: u64,
    window: usize,
    capacity: usize,
    mode: MidMode,
    commands: usize,
    stats: &mut Stats,
) {
    let limits = Limits::default();
    let mut dense = DenseBook::with_config(
        limits,
        DenseConfig {
            window_ticks: window,
            order_capacity: capacity,
        },
    );
    let mut base = BaselineBook::with_limits(limits);
    let effective = dense.window().1 as i64;
    let mut generator = Gen::new(seed, effective, mode);
    let mut check_rng = SplitMix64::new(seed ^ 0xa5a5_a5a5);
    let (mut got, mut want): (Vec<Event>, Vec<Event>) = (Vec::new(), Vec::new());
    let mut n = 0;
    while n < commands {
        for cmd in generator.next(&dense) {
            got.clear();
            want.clear();
            dense.process(cmd, &mut got);
            base.process(cmd, &mut want);
            assert_eq!(
                got, want,
                "seed {seed:#x} window {window} {mode:?}: events differ at command {n}: {cmd:?}\n{dense:?}"
            );
            let (wb, wl) = dense.window();
            let outside = |p: Price| p < wb || p.0 >= wb.0 + wl as i64;
            if dense.best_bid().is_some_and(|l| outside(l.price))
                || dense.best_ask().is_some_and(|l| outside(l.price))
            {
                stats.far_touch += 1;
            }
            if dense.far_levels() > 0 {
                stats.with_far += 1;
            }
            let full = n % 16 == 0 || got.len() > 6;
            compare(n, &cmd, &dense, &base, &mut check_rng, full);
            n += 1;
        }
    }
    // Drain: everything left must cancel identically.
    let depth = base.depth(usize::MAX);
    let ids: Vec<OrderId> = depth
        .bids
        .iter()
        .flat_map(|l| base.queue(Side::Buy, l.price))
        .chain(
            depth
                .asks
                .iter()
                .flat_map(|l| base.queue(Side::Sell, l.price)),
        )
        .map(|o| o.id)
        .collect();
    for id in ids {
        let cmd = Command::Cancel { id };
        got.clear();
        want.clear();
        dense.process(cmd, &mut got);
        base.process(cmd, &mut want);
        assert_eq!(got, want, "seed {seed:#x}: drain {cmd:?}");
        compare(n, &cmd, &dense, &base, &mut check_rng, false);
    }
    assert!(dense.is_empty() && base.is_empty());
    assert_eq!(dense.far_levels(), 0, "fallback map not emptied: {dense:?}");
    stats.recentres += dense.recentres();
}

fn sweep(window: usize, capacity: usize, mode: MidMode, salt: u64) {
    let seeds = env_or("DENSE_FUZZ_SEEDS", DEFAULT_SEEDS);
    let commands = env_or("DENSE_FUZZ_COMMANDS", DEFAULT_COMMANDS);
    let mut stats = Stats::default();
    for s in 0..seeds {
        let seed = 0x0dd5_eed0_0000_0000 ^ (salt << 32) ^ s.wrapping_mul(0x9e37_79b9);
        run_seed(seed, window, capacity, mode, commands, &mut stats);
    }
    eprintln!("window {window} {mode:?}: {seeds} seeds x {commands} commands, {stats:?}");
    assert!(
        stats.far_touch > 0,
        "the sweep never put a touch in the fallback map"
    );
    assert!(
        stats.recentres > 0 || matches!(mode, MidMode::Floor),
        "the sweep never re-centred the window"
    );
}

#[test]
fn tiny_window_4_walk() {
    sweep(4, 1, MidMode::Walk, 1);
}

#[test]
fn tiny_window_8_oscillate() {
    sweep(8, 2, MidMode::Oscillate, 2);
}

#[test]
fn window_64_walk() {
    sweep(64, 4, MidMode::Walk, 3);
}

#[test]
fn window_64_oscillate() {
    sweep(64, 4, MidMode::Oscillate, 4);
}

#[test]
fn window_64_floor() {
    sweep(64, 4, MidMode::Floor, 5);
}

#[test]
fn window_128_oscillate() {
    sweep(128, 64, MidMode::Oscillate, 6);
}

#[test]
fn default_window_walk() {
    sweep(2048, 4096, MidMode::Walk, 7);
}

#[test]
fn default_window_oscillate() {
    sweep(2048, 16, MidMode::Oscillate, 8);
}

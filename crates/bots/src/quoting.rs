//! Market-maker quoting: a ladder of bids and asks around an inventory-skewed
//! reservation price, and the fair-value random walk it follows.

use engine::Side;

use crate::rng::Rng;

/// Shape of one maker's ladder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuoteParams {
    /// Distance in ticks from the reservation price to the best quote on each side.
    pub half_spread: f64,
    /// Ticks between consecutive levels.
    pub level_step: i64,
    /// Levels per side.
    pub levels: usize,
    /// Quantity at the best level.
    pub base_qty: i64,
    /// Extra quantity per level deeper.
    pub qty_step: i64,
    /// Ticks the reservation price moves per lot of inventory (against the position).
    pub skew_per_lot: f64,
    /// At this absolute inventory the side that would grow it stops quoting.
    pub max_inventory: i64,
}

/// One resting quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quote {
    pub side: Side,
    pub price: i64,
    pub qty: i64,
}

/// Desired quotes, best first on each side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ladder {
    pub bids: Vec<Quote>,
    pub asks: Vec<Quote>,
}

/// Fair value shifted against the inventory: a long maker lowers both quotes
/// (sells more readily, buys less readily), a short one raises them.
#[must_use]
pub fn reservation(fair: f64, inventory: i64, skew_per_lot: f64) -> f64 {
    fair - skew_per_lot * inventory as f64
}

/// The ladder a maker wants given the fair value and its inventory.
///
/// Guarantees: best bid < best ask, prices are positive, levels are strictly
/// ordered best first, quantities are positive. The side that would grow the
/// position shrinks linearly with `|inventory| / max_inventory` and is empty
/// at the limit.
#[must_use]
pub fn ladder(p: &QuoteParams, fair: f64, inventory: i64) -> Ladder {
    let r = reservation(fair, inventory, p.skew_per_lot);
    let best_bid = (r - p.half_spread).floor() as i64;
    let best_ask = ((r + p.half_spread).ceil() as i64).max(best_bid + 1);
    let load = if p.max_inventory > 0 {
        (inventory.unsigned_abs() as f64 / p.max_inventory as f64).min(1.0)
    } else {
        1.0
    };
    let (bid_scale, ask_scale) = match inventory.signum() {
        1 => (1.0 - load, 1.0),
        -1 => (1.0, 1.0 - load),
        _ => (1.0, 1.0),
    };
    let step = p.level_step.max(1);
    let side_quotes = |side: Side, best: i64, dir: i64, scale: f64| -> Vec<Quote> {
        if scale <= 0.0 {
            return Vec::new();
        }
        (0..p.levels)
            .map(|i| {
                let i = i as i64;
                let qty = ((p.base_qty + i * p.qty_step) as f64 * scale).round() as i64;
                Quote {
                    side,
                    price: best + dir * i * step,
                    qty: qty.max(1),
                }
            })
            .take_while(|q| q.price >= 1)
            .collect()
    };
    Ladder {
        bids: side_quotes(Side::Buy, best_bid, -1, bid_scale),
        asks: side_quotes(Side::Sell, best_ask, 1, ask_scale),
    }
}

/// Mean-reverting Gaussian random walk of the fair value, in ticks.
#[derive(Debug, Clone)]
pub struct FairWalk {
    value: f64,
    anchor: f64,
    sigma: f64,
    reversion: f64,
}

impl FairWalk {
    /// Starts at `anchor`; each step adds `N(0, sigma)` and pulls back by
    /// `reversion` times the distance to the anchor.
    #[must_use]
    pub fn new(anchor: f64, sigma: f64, reversion: f64) -> Self {
        Self {
            value: anchor,
            anchor,
            sigma,
            reversion,
        }
    }

    #[must_use]
    pub fn value(&self) -> f64 {
        self.value
    }

    pub fn step(&mut self, rng: &mut Rng) -> f64 {
        let pull = self.reversion * (self.anchor - self.value);
        self.value = (self.value + pull + self.sigma * rng.normal()).max(1.0);
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> QuoteParams {
        QuoteParams {
            half_spread: 2.0,
            level_step: 1,
            levels: 5,
            base_qty: 10,
            qty_step: 5,
            skew_per_lot: 0.05,
            max_inventory: 200,
        }
    }

    #[test]
    fn flat_inventory_quotes_symmetrically_around_fair() {
        let l = ladder(&params(), 100.0, 0);
        let bids: Vec<i64> = l.bids.iter().map(|q| q.price).collect();
        let asks: Vec<i64> = l.asks.iter().map(|q| q.price).collect();
        assert_eq!(bids, vec![98, 97, 96, 95, 94]);
        assert_eq!(asks, vec![102, 103, 104, 105, 106]);
        let qtys: Vec<i64> = l.bids.iter().map(|q| q.qty).collect();
        assert_eq!(qtys, vec![10, 15, 20, 25, 30]);
        assert_eq!(qtys, l.asks.iter().map(|q| q.qty).collect::<Vec<_>>());
        assert!(l.bids.iter().all(|q| q.side == Side::Buy));
        assert!(l.asks.iter().all(|q| q.side == Side::Sell));
    }

    #[test]
    fn long_inventory_skews_quotes_down_and_shrinks_bids() {
        let flat = ladder(&params(), 100.0, 0);
        let long = ladder(&params(), 100.0, 100); // reservation 95
        assert_eq!(long.bids[0].price, 93);
        assert_eq!(long.asks[0].price, 97);
        assert!(long.asks[0].price < flat.asks[0].price);
        // Half the limit: bids at half size, asks unchanged.
        assert_eq!(long.bids[0].qty, 5);
        assert_eq!(long.asks[0].qty, 10);
    }

    #[test]
    fn short_inventory_skews_quotes_up_and_shrinks_asks() {
        let short = ladder(&params(), 100.0, -100); // reservation 105
        assert_eq!(short.bids[0].price, 103);
        assert_eq!(short.asks[0].price, 107);
        assert_eq!(short.asks[0].qty, 5);
        assert_eq!(short.bids[0].qty, 10);
    }

    #[test]
    fn at_inventory_limit_the_growing_side_stops_quoting() {
        let long = ladder(&params(), 100.0, 250);
        assert!(long.bids.is_empty());
        assert_eq!(long.asks.len(), 5);
        let short = ladder(&params(), 100.0, -200);
        assert!(short.asks.is_empty());
        assert_eq!(short.bids.len(), 5);
    }

    #[test]
    fn prices_never_go_below_one_tick() {
        let l = ladder(&params(), 3.0, 0);
        assert_eq!(l.bids.iter().map(|q| q.price).collect::<Vec<_>>(), vec![1]);
        assert_eq!(l.asks.len(), 5);
    }

    #[test]
    fn ladder_invariants_hold_for_random_inputs() {
        let mut rng = Rng::new(99);
        for _ in 0..20_000 {
            let p = QuoteParams {
                half_spread: rng.uniform(0.1, 6.0),
                level_step: rng.range(1, 4),
                levels: rng.range(1, 8) as usize,
                base_qty: rng.range(1, 50),
                qty_step: rng.range(0, 10),
                skew_per_lot: rng.uniform(0.0, 0.1),
                max_inventory: rng.range(1, 500),
            };
            let fair = rng.uniform(1.0, 20_000.0);
            let inv = rng.range(-600, 600);
            let l = ladder(&p, fair, inv);
            if let (Some(b), Some(a)) = (l.bids.first(), l.asks.first()) {
                assert!(b.price < a.price, "crossed: {p:?} fair {fair} inv {inv}");
            }
            assert!(l.bids.windows(2).all(|w| w[0].price > w[1].price));
            assert!(l.asks.windows(2).all(|w| w[0].price < w[1].price));
            assert!(l
                .bids
                .iter()
                .chain(&l.asks)
                .all(|q| q.price >= 1 && q.qty >= 1));
            assert!(l.bids.len() <= p.levels && l.asks.len() <= p.levels);
        }
    }

    #[test]
    fn fair_walk_is_reproducible_and_mean_reverting() {
        let run = |seed| {
            let mut rng = Rng::new(seed);
            let mut w = FairWalk::new(10_000.0, 0.8, 0.01);
            (0..50_000).map(|_| w.step(&mut rng)).collect::<Vec<f64>>()
        };
        let a = run(5);
        assert_eq!(a, run(5));
        assert_ne!(a, run(6));
        // Stationary std is sigma / sqrt(2k) ~ 5.7 ticks; stay well inside 60.
        assert!(a.iter().all(|v| (v - 10_000.0).abs() < 60.0));
        let moved = a
            .windows(2)
            .filter(|w| w[0].round() != w[1].round())
            .count();
        assert!(moved > 10_000, "the walk actually moves: {moved}");
    }
}

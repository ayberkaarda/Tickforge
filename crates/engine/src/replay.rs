//! Seeded, reproducible command streams for replay and determinism tests.
//!
//! The PRNG is implemented here (SplitMix64) rather than taken from `rand`, so a
//! seed yields the same stream forever, regardless of dependency versions.

use crate::messages::Command;
use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

/// SplitMix64: tiny, fast, full-period 64-bit generator (Steele, Lea, Flood 2014).
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// A generator seeded with `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (Lemire's multiply-shift; the tiny bias is irrelevant
    /// here and keeps the stream branch-free). `n` must be non-zero.
    pub fn below(&mut self, n: u64) -> u64 {
        debug_assert!(n > 0);
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    /// Uniform in `lo..=hi`.
    pub fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        debug_assert!(lo <= hi);
        let span = hi.abs_diff(lo) + 1;
        lo.wrapping_add_unsigned(self.below(span))
    }

    /// True with probability `per_mille / 1000`.
    pub fn chance(&mut self, per_mille: u64) -> bool {
        self.below(1000) < per_mille
    }
}

/// Infinite iterator of realistic order flow around a drifting mid price.
///
/// Mix (per command): ~55% limit orders (mostly passive within 25 ticks of the
/// mid on their own side, ~15% marketable), ~10% market orders, ~20% cancels and
/// ~15% amends of ids the generator believes are live, plus a trickle of
/// invalid input (unknown ids, duplicate ids, zero quantities) so reject paths
/// are exercised. Once the generator tracks [`CommandGen::MAX_LIVE`] ids it
/// cancels instead, which keeps the book bounded and lifts the effective cancel
/// share to roughly 40%, still below real venues' cancel-to-order ratios. The generator does not see fills, so some cancels and amends
/// target orders that already traded away, as real clients' do.
///
/// By default every order uses account `0` and no self-trade prevention; that
/// stream is pinned by the determinism hash. [`CommandGen::with_self_trade`]
/// spreads orders over a few accounts with random self-trade modes instead.
#[derive(Debug, Clone)]
pub struct CommandGen {
    rng: SplitMix64,
    mid: i64,
    next_id: u64,
    live: Vec<(OrderId, Side)>,
    /// Accounts orders are spread over; `0` leaves every order on account `0`
    /// without self-trade prevention and draws no extra random numbers.
    accounts: u32,
}

impl CommandGen {
    const START_MID: i64 = 10_000;
    const MIN_MID: i64 = 200;
    /// Most ids the generator tracks as live before it forces cancels.
    pub const MAX_LIVE: usize = 2_000;

    /// A generator for `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            rng: SplitMix64::new(seed),
            mid: Self::START_MID,
            next_id: 1,
            live: Vec::with_capacity(Self::MAX_LIVE + 1),
            accounts: 0,
        }
    }

    /// Spread new orders over `accounts` accounts, each with a uniformly random
    /// [`StpMode`]. `0` restores the default stream.
    #[must_use]
    pub fn with_self_trade(mut self, accounts: u32) -> Self {
        self.accounts = accounts;
        self
    }

    /// Account and self-trade mode for the next new order.
    fn owner(&mut self) -> (AccountId, StpMode) {
        if self.accounts == 0 {
            return (AccountId(0), StpMode::None);
        }
        let account = AccountId(self.rng.below(u64::from(self.accounts)) as u32);
        let stp = match self.rng.below(4) {
            0 => StpMode::None,
            1 => StpMode::CancelNewest,
            2 => StpMode::CancelOldest,
            _ => StpMode::CancelBoth,
        };
        (account, stp)
    }

    /// The first `n` commands for `seed`.
    #[must_use]
    pub fn generate(seed: u64, n: usize) -> Vec<Command> {
        Self::new(seed).take(n).collect()
    }

    /// Current mid price in ticks.
    #[must_use]
    pub fn mid(&self) -> i64 {
        self.mid
    }

    fn side(&mut self) -> Side {
        if self.rng.below(2) == 0 {
            Side::Buy
        } else {
            Side::Sell
        }
    }

    fn qty(&mut self) -> Qty {
        if self.rng.chance(20) {
            Qty(self.rng.range_i64(200, 2_000))
        } else {
            Qty(self.rng.range_i64(1, 100))
        }
    }

    /// A limit price for `side`: usually passive, sometimes crossing the mid.
    fn limit_price(&mut self, side: Side) -> Price {
        let offset = if self.rng.chance(150) {
            -self.rng.range_i64(0, 3)
        } else {
            // Sum of two uniforms: denser near the touch, thinning out to 25.
            1 + self.rng.range_i64(0, 4) + self.rng.range_i64(0, 20)
        };
        Price(match side {
            Side::Buy => self.mid - offset,
            Side::Sell => self.mid + offset,
        })
    }

    fn fresh_id(&mut self) -> OrderId {
        let id = OrderId(self.next_id);
        self.next_id += 1;
        id
    }

    fn new_limit(&mut self) -> Command {
        let side = self.side();
        let price = self.limit_price(side);
        let qty = self.qty();
        let id = if !self.live.is_empty() && self.rng.chance(5) {
            // Re-use a live id: exercises the duplicate-id reject.
            self.live[self.rng.below(self.live.len() as u64) as usize].0
        } else {
            let id = self.fresh_id();
            self.live.push((id, side));
            id
        };
        let (account, stp) = self.owner();
        Command::NewOrder {
            id,
            side,
            kind: OrderKind::Limit { price },
            qty,
            account,
            stp,
        }
    }

    fn new_market(&mut self) -> Command {
        let side = self.side();
        let qty = if self.rng.chance(30) {
            Qty(self.rng.range_i64(1_000, 10_000)) // occasional sweep
        } else {
            Qty(self.rng.range_i64(1, 60))
        };
        let (account, stp) = self.owner();
        Command::NewOrder {
            id: self.fresh_id(),
            side,
            kind: OrderKind::Market,
            qty,
            account,
            stp,
        }
    }

    fn cancel(&mut self) -> Command {
        if self.live.is_empty() || self.rng.chance(20) {
            // Never-issued id: unknown-id reject.
            return Command::Cancel {
                id: OrderId(self.next_id + 1_000_000),
            };
        }
        let idx = self.rng.below(self.live.len() as u64) as usize;
        let (id, _) = self.live.swap_remove(idx);
        Command::Cancel { id }
    }

    fn amend(&mut self) -> Command {
        if self.live.is_empty() {
            return self.new_limit();
        }
        let (id, side) = self.live[self.rng.below(self.live.len() as u64) as usize];
        let new_price = if self.rng.below(2) == 0 {
            None
        } else {
            Some(self.limit_price(side))
        };
        let new_qty = if self.rng.chance(10) {
            Qty(0)
        } else {
            Qty(self.rng.range_i64(1, 120))
        };
        Command::Amend {
            id,
            new_price,
            new_qty,
        }
    }
}

impl Iterator for CommandGen {
    type Item = Command;

    fn next(&mut self) -> Option<Command> {
        if self.rng.chance(125) {
            self.mid = (self.mid + self.rng.range_i64(-2, 2)).max(Self::MIN_MID);
        }
        if self.live.len() >= Self::MAX_LIVE {
            return Some(self.cancel());
        }
        let roll = self.rng.below(100);
        Some(match roll {
            0..=54 => self.new_limit(),
            55..=64 => self.new_market(),
            65..=84 => self.cancel(),
            _ => self.amend(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_matches_reference_output() {
        // First outputs for seed 1234567 from the reference implementation.
        let mut r = SplitMix64::new(1_234_567);
        assert_eq!(r.next_u64(), 6_457_827_717_110_365_317);
        assert_eq!(r.next_u64(), 3_203_168_211_198_807_973);
        assert_eq!(r.next_u64(), 9_817_491_932_198_370_423);
    }

    #[test]
    fn ranges_stay_in_bounds() {
        let mut r = SplitMix64::new(9);
        for _ in 0..10_000 {
            let v = r.range_i64(-3, 3);
            assert!((-3..=3).contains(&v));
            assert!(r.below(7) < 7);
        }
    }

    #[test]
    fn same_seed_same_stream_different_seed_different_stream() {
        let a = CommandGen::generate(42, 5_000);
        assert_eq!(a, CommandGen::generate(42, 5_000));
        assert_ne!(a, CommandGen::generate(43, 5_000));
    }

    #[test]
    fn self_trade_streams_spread_accounts_and_modes() {
        let cmds: Vec<Command> = CommandGen::new(3).with_self_trade(3).take(5_000).collect();
        let mut seen = std::collections::HashSet::new();
        for c in &cmds {
            if let Command::NewOrder { account, stp, .. } = *c {
                assert!(account.0 < 3);
                seen.insert((account, stp));
            }
        }
        assert_eq!(seen.len(), 12);
        assert_eq!(
            CommandGen::new(3)
                .with_self_trade(0)
                .take(500)
                .collect::<Vec<_>>(),
            CommandGen::generate(3, 500)
        );
    }

    #[test]
    fn stream_has_the_intended_mix() {
        let cmds = CommandGen::generate(7, 50_000);
        let mut limits = 0;
        let mut markets = 0;
        let mut cancels = 0;
        let mut amends = 0;
        for c in &cmds {
            match c {
                Command::NewOrder {
                    kind: OrderKind::Limit { .. },
                    ..
                } => limits += 1,
                Command::NewOrder { .. } => markets += 1,
                Command::Cancel { .. } => cancels += 1,
                Command::Amend { .. } => amends += 1,
            }
        }
        for (name, n, lo, hi) in [
            ("limit", limits, 15_000, 32_000),
            ("market", markets, 3_500, 6_500),
            ("cancel", cancels, 7_500, 22_000),
            ("amend", amends, 3_000, 9_000),
        ] {
            assert!((lo..=hi).contains(&n), "{name}: {n}");
        }
    }
}

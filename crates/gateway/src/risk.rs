//! Pre-trade risk checks, per account ([`crate::accounts`]: a named account
//! shared by the sessions bound to it, or a session's ephemeral account).
//!
//! All of this state lives on the bridge thread, the gateway's single ordering
//! point: a request is checked and, if it passes, its exposure is reserved and
//! the command is sent in the same step, so no other request can slip in
//! between check and send. See `docs/PROTOCOL.md` ("Pre-trade risk") for the
//! rules as clients see them.
//!
//! # Exposure
//!
//! For each account and side the gateway tracks
//!
//! - `position`: net lots from fills only (long positive);
//! - `open[side]`: the open quantity (`leaves`) of every live order on that
//!   side, counted from the moment the bridge sends the order (so in-flight and
//!   market orders count too) until it fills, is cancelled or is rejected;
//! - `held[side]`: what amends still in flight may add (see below).
//!
//! Long exposure is `position + open[buy] + held[buy]`, short exposure is
//! `-position + open[sell] + held[sell]`; each must stay within
//! `max_position`. A fill moves quantity from `open` into `position`, so it
//! never raises either exposure: events the bridge has not seen yet (commands
//! still queued in the engine) can only lower them, which makes the check an
//! exact upper bound without waiting for the engine.
//!
//! An amend sets the order's open quantity to its new value `q` whenever the
//! engine applies it, possibly after fills the bridge has not seen yet. If `f`
//! lots of the order's `leaves` fill first (`f < leaves`, or the order is gone
//! and the amend fails), the order then accounts for `f + q <= leaves - 1 + q`
//! lots of exposure. So until any amend completes, `q - 1` is held on top of
//! the order's current open quantity: the tight worst case. An amend that
//! raises the quantity must fit with that hold. One that lowers (or keeps) it
//! is refused for position only while the exposure is already past the limit,
//! so that an account at its limit can always cut size; the price of that is
//! one bounded window: if fills land in the engine before it applies, the
//! order's open quantity is reset to `q`, which can take the exposure past the
//! limit by at most the lots filled in that window (less than `q`). The hold
//! keeps the overrun from adding up: it counts until the amend completes and
//! the overrun stays in the exposure after, so no other amend of the account
//! passes until the exposure is back within the limit. Cancel never adds
//! exposure and is never checked.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use engine::{OrderKind, Side, StpMode};

use crate::md::L2Book;
use crate::protocol::Reason;

const DEFAULT_REFERENCE_TRADE_TTL_S: u64 = 60;
const DEFAULT_REFERENCE_COLLAR_BPS: u32 = 2_000;

/// Risk limits. Every limit is per order or per account; `0` disables it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskConfig {
    /// Largest quantity (lots) of one order, or of an amend's new quantity.
    /// Reject: `max_order_size`.
    pub max_order_size: i64,
    /// Largest notional (price ticks x lots) of one order: limit price x qty
    /// for limit orders and amends, the estimated sweep cost for market
    /// orders. Reject: `max_notional`.
    pub max_notional: i64,
    /// Price band half-width in basis points of the reference price.
    pub price_band_bps: u32,
    /// Smallest price band half-width in ticks: the band is the larger of this
    /// and `price_band_bps`. With both `0` there is no band. Reject:
    /// `price_band`.
    pub price_band_ticks: i64,
    /// Seconds a one-sided or empty book keeps the trade anchor, counted from
    /// the later of the trade and the moment the book stopped being two-sided.
    /// Zero disables the trade anchor.
    pub reference_trade_ttl_s: u64,
    /// Opening and fallback anchor in ticks when no trade anchor is available.
    /// Unset by default.
    pub reference_price: Option<i64>,
    /// Hard limit, in basis points of `reference_price`, on how far the anchor
    /// and the band's reference may move from `reference_price`, 1 to 10,000;
    /// no effect without a `reference_price`.
    pub reference_collar_bps: u32,
    /// Largest long or short exposure of an account in lots (position plus
    /// open orders on the side that would grow it). Reject: `position_limit`.
    pub max_position: i64,
}

impl Default for RiskConfig {
    /// Wide enough that the demo bots never reach them (the whale's 3-5 level
    /// sweeps are a few thousand lots at most, a few ticks from the touch).
    fn default() -> Self {
        Self {
            max_order_size: 100_000,
            max_notional: 1_000_000_000,
            price_band_bps: 500,
            price_band_ticks: 50,
            reference_trade_ttl_s: DEFAULT_REFERENCE_TRADE_TTL_S,
            reference_price: None,
            reference_collar_bps: DEFAULT_REFERENCE_COLLAR_BPS,
            max_position: 100_000,
        }
    }
}

impl RiskConfig {
    /// No limits at all.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            max_order_size: 0,
            max_notional: 0,
            price_band_bps: 0,
            price_band_ticks: 0,
            reference_trade_ttl_s: DEFAULT_REFERENCE_TRADE_TTL_S,
            reference_price: None,
            reference_collar_bps: DEFAULT_REFERENCE_COLLAR_BPS,
            max_position: 0,
        }
    }

    /// Checks that risk limits are non-negative, an enabled band has a tick
    /// floor of at least 1, any configured reference price is positive and
    /// the reference collar is 1 to 10,000 basis points.
    ///
    /// # Errors
    /// A description of the invalid setting.
    pub fn validate(&self) -> Result<(), String> {
        let band = self.price_band_bps != 0 || self.price_band_ticks != 0;
        if band && self.price_band_ticks < 1 {
            return Err(format!(
                "price_band_ticks must be >= 1 when the price band is enabled (got bps {} ticks {}); set both to 0 to disable the band",
                self.price_band_bps, self.price_band_ticks
            ));
        }
        if let Some(price) = self.reference_price.filter(|&price| price <= 0) {
            return Err(format!("reference_price must be > 0 (got {price})"));
        }
        if !(1..=10_000).contains(&self.reference_collar_bps) {
            return Err(format!(
                "reference_collar_bps must be in 1..=10000 (got {})",
                self.reference_collar_bps
            ));
        }
        for (name, v) in [
            ("max_order_size", self.max_order_size),
            ("max_notional", self.max_notional),
            ("max_position", self.max_position),
        ] {
            if v < 0 {
                return Err(format!("{name} must be >= 0 (got {v})"));
            }
        }
        Ok(())
    }

    /// Half-width of the band around `reference`, `None` when there is no band.
    fn band(&self, reference: i64) -> Option<i64> {
        if self.price_band_bps == 0 && self.price_band_ticks == 0 {
            return None;
        }
        let pct = i128::from(reference) * i128::from(self.price_band_bps) / 10_000;
        let pct = i64::try_from(pct).unwrap_or(i64::MAX);
        // `validate` keeps the tick floor >= 1; never a zero-width band.
        Some(pct.max(self.price_band_ticks).max(1))
    }

    /// `price` held within the collar around the configured reference price.
    fn collar(&self, price: i64) -> i64 {
        self.reference_price.map_or(price, |reference| {
            let width = i128::from(reference) * i128::from(self.reference_collar_bps) / 10_000;
            let width = i64::try_from(width).unwrap_or(i64::MAX).max(1);
            price.clamp(
                reference.saturating_sub(width),
                reference.saturating_add(width),
            )
        })
    }
}

/// `limit > 0` and `value > limit`.
fn over(value: i128, limit: i64) -> bool {
    limit > 0 && value > i128::from(limit)
}

/// Exposure an in-flight amend to `qty` may add beyond the order's current
/// open quantity (see the module docs).
const fn amend_hold(qty: i64) -> i64 {
    if qty > 0 {
        qty - 1
    } else {
        0
    }
}

const fn idx(side: Side) -> usize {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Account {
    position: i64,
    open: [i64; 2],
    held: [i64; 2],
    /// Open quantity of live limit orders per side and price, as far as the
    /// book the bridge has processed shows them: liquidity a market order of
    /// the account would not trade with under `cancel_oldest` self-trade
    /// prevention. An order counts here from the engine event that put it
    /// in the book, not from its send, so this never holds more than the
    /// book's level does.
    resting: [BTreeMap<i64, i64>; 2],
    /// The owner is gone; drop the account once nothing is open or held.
    closed: bool,
}

impl Account {
    fn exposure(&self, side: Side) -> i128 {
        let i = idx(side);
        let pos = match side {
            Side::Buy => i128::from(self.position),
            Side::Sell => -i128::from(self.position),
        };
        pos + i128::from(self.open[i]) + i128::from(self.held[i])
    }

    fn idle(&self) -> bool {
        self.open == [0, 0] && self.held == [0, 0]
    }

    /// `qty` more (or fewer) open lots on `side` are shown at `price`.
    fn show(&mut self, side: Side, price: Option<i64>, qty: i64) {
        if let Some(price) = price {
            let level = &mut self.resting[idx(side)];
            let left = level.entry(price).or_default();
            *left += qty;
            if *left <= 0 {
                level.remove(&price);
            }
        }
    }
}

/// What the risk layer knows about one account (tests).
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AccountView {
    /// Net position from fills (long positive).
    pub position: i64,
    /// Open quantity of live buy orders, plus in-flight buy amends.
    pub open_buy: i64,
    /// Open quantity of live sell orders, plus in-flight sell amends.
    pub open_sell: i64,
}

/// Risk state: accounts, the bridge's view of the book and the last eligible trade.
#[derive(Debug)]
pub(crate) struct Risk {
    config: RiskConfig,
    accounts: HashMap<u64, Account>,
    /// Book as of the last engine event the bridge handled.
    book: L2Book,
    last_trade: Option<(i64, Instant)>,
    /// When the book last stopped being two-sided; `None` while two-sided.
    one_sided_since: Option<Instant>,
}

impl Risk {
    pub(crate) fn new(config: RiskConfig) -> Self {
        Self {
            config,
            accounts: HashMap::new(),
            book: L2Book::default(),
            last_trade: None,
            one_sided_since: None,
        }
    }

    fn mid(&self) -> Option<i64> {
        let bid = *self.book.bids.keys().next_back()?;
        let ask = *self.book.asks.keys().next()?;
        Some(bid + (ask - bid) / 2)
    }

    /// The trade anchor while it is fresh: its age runs from the later of the
    /// trade and the moment the book stopped being two-sided.
    fn recent_trade(&self, now: Instant) -> Option<i64> {
        let (price, traded_at) = self.last_trade?;
        let since = self.one_sided_since.map_or(traded_at, |t| t.max(traded_at));
        (now.saturating_duration_since(since)
            < Duration::from_secs(self.config.reference_trade_ttl_s))
        .then_some(price)
    }

    fn reference(&self) -> Option<i64> {
        self.reference_at(self.mid(), Instant::now())
    }

    /// Use the mid when present, bounded by the anchor's band. On a one-sided
    /// or empty book, use the anchor directly. Both stay within the collar
    /// around the configured reference price.
    fn reference_at(&self, mid: Option<i64>, now: Instant) -> Option<i64> {
        let trade = if mid.is_some() {
            self.last_trade.map(|(price, _)| price)
        } else {
            self.recent_trade(now)
        };
        let anchor = trade
            .or(self.config.reference_price)
            .map(|price| self.config.collar(price));
        let reference = match (mid, anchor) {
            (Some(mid), Some(anchor)) => Some(self.config.band(anchor).map_or(mid, |width| {
                mid.clamp(anchor.saturating_sub(width), anchor.saturating_add(width))
            })),
            _ => mid.or(anchor),
        };
        reference.map(|price| self.config.collar(price))
    }

    /// Whether the book shows bids and asks from accounts other than the two
    /// distinct `parties`.
    fn two_sided_without(&self, parties: [Option<u64>; 2]) -> bool {
        let others = |side: Side, levels: &BTreeMap<i64, i64>| {
            levels.iter().any(|(price, &qty)| {
                let own: i64 = parties
                    .iter()
                    .flatten()
                    .filter_map(|p| self.accounts.get(p)?.resting[idx(side)].get(price))
                    .sum();
                qty > own
            })
        };
        others(Side::Buy, &self.book.bids) && others(Side::Sell, &self.book.asks)
    }

    /// Estimated sweep of a market order of `qty` on `side`: (cost in ticks x
    /// lots, worst price reached, best opposite price). Quantity in `skip`
    /// (per price) is left out of the book. Quantity beyond the visible book
    /// is priced at the worst visible level. `None` when the opposite side is
    /// empty.
    fn sweep(
        &self,
        side: Side,
        qty: i64,
        skip: Option<&BTreeMap<i64, i64>>,
    ) -> Option<(i128, i64, i64)> {
        let levels: Box<dyn Iterator<Item = (&i64, &i64)>> = match side {
            Side::Buy => Box::new(self.book.asks.iter()),
            Side::Sell => Box::new(self.book.bids.iter().rev()),
        };
        let (mut best, mut worst) = (None, 0);
        let (mut left, mut cost) = (i128::from(qty), 0i128);
        for (&price, &level_qty) in levels {
            let skipped = skip.and_then(|s| s.get(&price)).copied().unwrap_or(0);
            let level_qty = level_qty - skipped;
            if level_qty <= 0 {
                continue;
            }
            best.get_or_insert(price);
            worst = price;
            let take = left.min(i128::from(level_qty));
            cost += take * i128::from(price);
            left -= take;
            if left == 0 {
                break;
            }
        }
        let best = best?;
        cost += left * i128::from(worst);
        Some((cost, worst, best))
    }

    fn outside_band(&self, reference: Option<i64>, price: i64) -> bool {
        reference
            .and_then(|r| self.config.band(r).map(|w| (r, w)))
            .is_some_and(|(r, w)| (i128::from(price) - i128::from(r)).abs() > i128::from(w))
    }

    fn check_position(&self, owner: u64, side: Side, extra: i64) -> Result<(), Reason> {
        let exposure = self.accounts.get(&owner).map_or(0, |a| a.exposure(side));
        if over(exposure + i128::from(extra), self.config.max_position) {
            return Err(Reason::PositionLimit);
        }
        Ok(())
    }

    /// Checks a new order. Order of checks: size, price band, notional,
    /// position.
    pub(crate) fn check_new(
        &self,
        owner: u64,
        side: Side,
        (kind, stp): (OrderKind, StpMode),
        qty: i64,
    ) -> Result<(), Reason> {
        let c = &self.config;
        if over(i128::from(qty), c.max_order_size) {
            return Err(Reason::MaxOrderSize);
        }
        let notional = match kind {
            OrderKind::Limit { price } => {
                // Check against the pre-order reference, including for the
                // first quote on either side of the book.
                if self.outside_band(self.reference(), price.0) {
                    return Err(Reason::PriceBand);
                }
                i128::from(qty) * i128::from(price.0)
            }
            // With `cancel_oldest`, the engine cancels the account's own
            // resting orders in the way and keeps sweeping past them (other
            // modes stop the sweep there, short of the estimate).
            OrderKind::Market => match self.sweep(side, qty, self.own(owner, side, stp)) {
                // Without a reference price, the band is anchored at the best
                // opposite price. The levels reached lie between `best` and
                // `worst`, so checking both checks them all.
                Some((cost, worst, best)) => {
                    let reference = self.reference().or(Some(best));
                    if self.outside_band(reference, best) || self.outside_band(reference, worst) {
                        return Err(Reason::PriceBand);
                    }
                    cost
                }
                // Nothing to trade against: the engine cancels it.
                None => 0,
            },
        };
        if over(notional, c.max_notional) {
            return Err(Reason::MaxNotional);
        }
        self.check_position(owner, side, qty)
    }

    /// Checks an amend of an order on `side`, currently `leaves` open at
    /// `price`, to `new_qty` and, if given, `new_price`. An amend that passes
    /// is held until it completes, whatever it does (see [`Self::hold`]).
    ///
    /// - Raising the quantity (at any price): size, band and notional at the
    ///   resulting price, and position counting `new_qty - 1` on top of what
    ///   is open (see the module docs).
    /// - Otherwise a new price is checked (band, notional), and the amend is
    ///   refused for position only if the exposure is already past the limit.
    pub(crate) fn check_amend(
        &self,
        account: u64,
        side: Side,
        (price, leaves): (Option<i64>, i64),
        new_price: Option<i64>,
        new_qty: i64,
    ) -> Result<(), Reason> {
        let c = &self.config;
        let raise = new_qty > leaves;
        if raise && over(i128::from(new_qty), c.max_order_size) {
            return Err(Reason::MaxOrderSize);
        }
        let checked_price = if raise {
            new_price.or(price)
        } else {
            new_price
        };
        if let Some(p) = checked_price {
            if self.outside_band(self.reference(), p) {
                return Err(Reason::PriceBand);
            }
            if over(i128::from(new_qty) * i128::from(p), c.max_notional) {
                return Err(Reason::MaxNotional);
            }
        }
        let extra = if raise { amend_hold(new_qty) } else { 0 };
        self.check_position(account, side, extra)
    }

    /// The account's own resting liquidity that a market order on `side`
    /// with `stp` would cancel rather than trade with.
    fn own(&self, owner: u64, side: Side, stp: StpMode) -> Option<&BTreeMap<i64, i64>> {
        if stp != StpMode::CancelOldest {
            return None;
        }
        let a = self.accounts.get(&owner)?;
        Some(&a.resting[idx(side.opposite())])
    }

    fn account(&mut self, owner: u64) -> &mut Account {
        self.accounts.entry(owner).or_default()
    }

    /// Forgets a closed account once nothing is open or held.
    fn tidy(&mut self, owner: u64) {
        if self
            .accounts
            .get(&owner)
            .is_some_and(|a| a.closed && a.idle())
        {
            self.accounts.remove(&owner);
        }
    }

    /// An order of `qty` was sent.
    pub(crate) fn opened(&mut self, owner: u64, side: Side, qty: i64) {
        self.account(owner).open[idx(side)] += qty;
    }

    /// What the book shows of an order on `side` went from `old` to `new`
    /// (price, lots). The bridge moves it only on the engine events that
    /// change the book, so it never counts more than the book shows.
    pub(crate) fn reshow(
        &mut self,
        owner: u64,
        side: Side,
        old: Option<(i64, i64)>,
        new: Option<(i64, i64)>,
    ) {
        if old == new {
            return;
        }
        let a = self.account(owner);
        if let Some((price, qty)) = old {
            a.show(side, Some(price), -qty);
        }
        if let Some((price, qty)) = new {
            a.show(side, Some(price), qty);
        }
    }

    /// A gone order's `(price, lots)` left the book. Unlike [`Self::reshow`],
    /// this never brings back an account that was already dropped.
    pub(crate) fn unshow(&mut self, owner: u64, side: Side, (price, qty): (i64, i64)) {
        if let Some(a) = self.accounts.get_mut(&owner) {
            a.show(side, Some(price), -qty);
        }
    }

    /// The open quantity of a live order changed by `delta` (amend applied).
    pub(crate) fn resized(&mut self, owner: u64, side: Side, delta: i64) {
        self.account(owner).open[idx(side)] += delta;
    }

    /// `qty` of an order on `side` traded.
    pub(crate) fn filled(&mut self, owner: u64, side: Side, qty: i64) {
        let a = self.account(owner);
        a.open[idx(side)] -= qty;
        a.position += match side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };
    }

    /// An order left with `leaves` still open (cancelled, rejected, unsent).
    pub(crate) fn released(&mut self, owner: u64, side: Side, leaves: i64) {
        if let Some(a) = self.accounts.get_mut(&owner) {
            a.open[idx(side)] -= leaves;
        }
        self.tidy(owner);
    }

    /// An amend to `qty` was sent.
    pub(crate) fn hold(&mut self, owner: u64, side: Side, qty: i64) {
        self.account(owner).held[idx(side)] += amend_hold(qty);
    }

    /// An amend sent with `qty` completed (applied or rejected).
    pub(crate) fn unhold(&mut self, owner: u64, side: Side, qty: i64) {
        if let Some(a) = self.accounts.get_mut(&owner) {
            a.held[idx(side)] -= amend_hold(qty);
        }
        self.tidy(owner);
    }

    /// The owner is gone; its account goes once its orders have.
    pub(crate) fn close(&mut self, owner: u64) {
        if let Some(a) = self.accounts.get_mut(&owner) {
            a.closed = true;
        }
        self.tidy(owner);
    }

    /// Retire an expired anchor between engine commands, when the book is
    /// fully updated. A repricing amend can briefly remove a side mid-command.
    pub(crate) fn expire_trade_anchor(&mut self) {
        if self.last_trade.is_some()
            && (self.book.bids.is_empty() || self.book.asks.is_empty())
            && self.recent_trade(Instant::now()).is_none()
        {
            self.last_trade = None;
        }
    }

    pub(crate) fn on_level(&mut self, side: Side, price: i64, qty: i64) {
        let was_two_sided = self.mid().is_some();
        self.book.set(side, price, qty);
        if self.mid().is_some() {
            self.one_sided_since = None;
        } else if was_two_sided {
            self.one_sided_since = Some(Instant::now());
        }
    }

    /// Only an in-band trade between distinct accounts can refresh the
    /// anchor, and only while the book is two-sided without the orders of
    /// the two accounts that traded: on a book only they quote, the trade
    /// executes but leaves the anchor alone. Trade events precede the filled
    /// level's delta. `maker` and `taker` are the accounts, when known.
    pub(crate) fn on_trade(&mut self, price: i64, maker: Option<u64>, taker: Option<u64>) {
        let same_account = maker.is_some() && maker == taker;
        if same_account || self.config.reference_trade_ttl_s == 0 {
            return;
        }
        let Some(mid) = self.mid() else { return };
        if !self.two_sided_without([maker, taker]) {
            return;
        }
        let now = Instant::now();
        if !self.outside_band(self.reference_at(Some(mid), now), price) {
            self.last_trade = Some((price, now));
        }
    }

    #[cfg(test)]
    pub(crate) fn view(&self, owner: u64) -> Option<AccountView> {
        self.accounts.get(&owner).map(|a| AccountView {
            position: a.position,
            open_buy: a.open[0] + a.held[0],
            open_sell: a.open[1] + a.held[1],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Price;

    fn limit(p: i64) -> OrderKind {
        OrderKind::Limit { price: Price(p) }
    }

    fn cfg() -> RiskConfig {
        RiskConfig {
            max_order_size: 100,
            max_notional: 50_000,
            price_band_bps: 1_000,
            price_band_ticks: 2,
            max_position: 150,
            ..RiskConfig::default()
        }
    }

    #[test]
    fn first_comer_cannot_anchor_the_price_band() {
        let mut r = Risk::new(RiskConfig::default());
        let off_market = 1_000_000;
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(off_market), StpMode::None), 1),
            Ok(())
        );
        r.opened(1, Side::Sell, 1);
        r.on_level(Side::Sell, off_market, 1);
        assert_eq!(
            r.check_new(2, Side::Buy, (limit(off_market), StpMode::None), 1),
            Ok(())
        );
        r.opened(2, Side::Buy, 1);
        r.on_trade(off_market, Some(1), Some(2));
        r.filled(1, Side::Sell, 1);
        r.filled(2, Side::Buy, 1);
        r.on_level(Side::Sell, off_market, 0);
        r.close(1);
        r.close(2);

        assert_eq!(
            r.check_new(3, Side::Buy, (limit(10_000), StpMode::None), 1),
            Ok(())
        );
    }

    #[test]
    fn band_uses_mid_then_eligible_last_trade_then_nothing() {
        let mut r = Risk::new(cfg());
        assert_eq!(r.reference(), None);
        // No reference: any limit price passes the band.
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(1), StpMode::None), 1),
            Ok(())
        );
        r.on_level(Side::Buy, 98, 5);
        assert_eq!(r.reference(), None);
        r.on_level(Side::Sell, 103, 5);
        r.on_trade(103, Some(1), Some(1));
        assert!(r.last_trade.is_none());
        r.on_trade(103, Some(1), Some(2));
        assert_eq!(r.reference(), Some(100), "two-sided book: mid");
        // 10% of 100 = 10 ticks.
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(110), StpMode::None), 1),
            Ok(())
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(111), StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(89), StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        r.on_level(Side::Sell, 103, 0);
        assert_eq!(r.reference(), Some(103), "one-sided book: last trade");

        // With no anchor, test the tick floor at a low mid: 10% of 10 is 1.
        let mut r = Risk::new(cfg());
        r.on_level(Side::Buy, 9, 1);
        r.on_level(Side::Sell, 11, 1);
        assert_eq!(r.reference(), Some(10));
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(12), StpMode::None), 1),
            Ok(())
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(13), StpMode::None), 1),
            Err(Reason::PriceBand)
        );
    }

    #[test]
    fn only_accepted_quotes_can_seed_a_trade_reference() {
        for configured in [false, true] {
            let mut c = crate::GatewayConfig::default();
            c.apply_risk_env(|key| {
                (configured && key == "TICKFORGE_RISK_REFERENCE_PRICE").then(|| "10000".to_owned())
            });
            let mut r = Risk::new(c.risk);
            let (bid, ask, probe, expected) = if configured {
                assert_eq!(
                    r.check_new(1, Side::Sell, (limit(1_000_001), StpMode::None), 1),
                    Err(Reason::PriceBand)
                );
                // The eligible trade's band reaches 11,000, past the opening band.
                (10_000, 10_500, 11_000, Ok(()))
            } else {
                (999_999, 1_000_001, 10_000, Err(Reason::PriceBand))
            };
            for (side, price) in [(Side::Sell, ask), (Side::Buy, bid)] {
                assert_eq!(
                    r.check_new(1, side, (limit(price), StpMode::None), 1),
                    Ok(())
                );
                r.on_level(side, price, 1);
            }
            assert_eq!(
                r.check_new(2, Side::Buy, (OrderKind::Market, StpMode::None), 1),
                Ok(())
            );
            r.on_trade(ask, Some(1), Some(2));
            assert_eq!(r.reference(), Some(bid + (ask - bid) / 2));
            r.on_level(Side::Sell, ask, 0);
            r.on_level(Side::Buy, bid, 0);
            assert_eq!(r.reference(), Some(ask));
            assert_eq!(
                r.check_new(3, Side::Buy, (limit(probe), StpMode::None), 1),
                expected
            );
        }
    }

    #[test]
    fn clamped_reference_follows_eligible_trades() {
        let mut r = Risk::new(RiskConfig {
            price_band_bps: 0,
            price_band_ticks: 10,
            reference_price: Some(100),
            reference_collar_bps: 10_000,
            ..cfg()
        });
        r.on_level(Side::Buy, 115, 1);
        r.on_level(Side::Sell, 125, 1);
        // The raw mid of 120 would qualify this trade. The reference of 110 does not.
        r.on_trade(125, Some(1), Some(2));
        assert!(r.last_trade.is_none());
        assert_eq!(r.reference(), Some(110));

        r.on_level(Side::Sell, 125, 0);
        r.on_level(Side::Sell, 150, 1);
        // The bid is now outside the raw mid's band and inside the clamped band.
        r.on_trade(115, Some(1), Some(2));
        assert_eq!(r.last_trade.map(|(price, _)| price), Some(115));
        assert_eq!(r.reference(), Some(125));
        r.on_level(Side::Sell, 150, 0);
        assert_eq!(r.reference(), Some(115));

        r.on_level(Side::Buy, 115, 0);
        r.on_level(Side::Buy, 90, 1);
        r.on_level(Side::Sell, 100, 1);
        assert_eq!(r.reference(), Some(105));
    }

    #[test]
    fn t7_quiet_live_market_after_ttl() {
        let mut r = Risk::new(RiskConfig {
            reference_trade_ttl_s: 1,
            reference_price: Some(10_000),
            ..RiskConfig::default()
        });
        r.on_level(Side::Buy, 12_146, 1);
        r.on_level(Side::Sell, 12_156, 2);
        // The live market traded more than two opening bands away and went quiet.
        r.last_trade = Some((12_151, Instant::now() - Duration::from_secs(2)));

        assert_eq!(
            r.check_new(1, Side::Sell, (limit(12_157), StpMode::None), 1),
            Ok(()),
            "maker can requote after the TTL"
        );
        // A repricing amend removes the old ask before adding its replacement.
        assert_eq!(
            r.check_amend(1, Side::Sell, (Some(12_156), 2), Some(12_157), 2),
            Ok(())
        );
        r.on_level(Side::Sell, 12_156, 0);
        r.on_level(Side::Sell, 12_157, 2);
        for kind in [limit(12_157), OrderKind::Market] {
            assert_eq!(
                r.check_new(2, Side::Buy, (kind, StpMode::None), 1),
                Ok(()),
                "taker can cross after the TTL"
            );
        }
        r.on_trade(12_157, Some(1), Some(2));
        assert_eq!(r.last_trade.map(|(price, _)| price), Some(12_157));
    }

    #[test]
    fn an_expired_trade_anchor_does_not_return_when_the_book_reopens() {
        let mut r = Risk::new(RiskConfig {
            reference_trade_ttl_s: 1,
            reference_price: Some(10_000),
            ..RiskConfig::default()
        });
        r.on_level(Side::Buy, 9_999, 1);
        // The last trade has aged past the TTL while the book is one-sided.
        r.last_trade = Some((12_151, Instant::now() - Duration::from_secs(2)));
        assert_eq!(r.reference(), Some(10_000));

        r.expire_trade_anchor();
        r.on_level(Side::Sell, 10_001, 1);
        assert_eq!(r.reference(), Some(10_000));
    }

    #[test]
    fn t7b_cancel_replace_on_a_quiet_thin_market() {
        let mut r = Risk::new(RiskConfig {
            reference_trade_ttl_s: 1,
            reference_price: Some(10_000),
            ..RiskConfig::default()
        });
        // One maker quote per side at the real price, far from the opening reference.
        r.on_level(Side::Buy, 12_146, 5);
        r.on_level(Side::Sell, 12_156, 5);
        // The market traded there and went quiet past the TTL.
        r.last_trade = Some((12_151, Instant::now() - Duration::from_secs(2)));

        // The maker re-prices its ask by cancel + new: the book is one-sided
        // across a command boundary.
        r.on_level(Side::Sell, 12_156, 0);
        r.expire_trade_anchor();
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(12_157), StpMode::None), 5),
            Ok(()),
            "maker can re-ask after a cancel"
        );
        r.on_level(Side::Sell, 12_157, 5);
        r.expire_trade_anchor();
        assert_eq!(
            r.check_new(2, Side::Buy, (limit(12_147), StpMode::None), 1),
            Ok(()),
            "two-sided again: honest bid at the real price"
        );

        // A book left one-sided for the TTL still loses the trade anchor.
        r.on_level(Side::Sell, 12_157, 0);
        r.one_sided_since = Some(Instant::now() - Duration::from_secs(2));
        r.expire_trade_anchor();
        assert_eq!(r.last_trade, None);
        assert_eq!(r.reference(), Some(10_000));
    }

    /// Rests `qty` of account `owner` at `price` as the bridge would.
    fn rest(r: &mut Risk, owner: u64, side: Side, price: i64, qty: i64) {
        r.opened(owner, side, qty);
        r.reshow(owner, side, None, Some((price, qty)));
        let level = match side {
            Side::Buy => r.book.bids.get(&price),
            Side::Sell => r.book.asks.get(&price),
        };
        let level = level.copied().unwrap_or(0);
        r.on_level(side, price, level + qty);
    }

    #[test]
    fn trades_refresh_the_anchor_only_on_a_book_others_quote() {
        let mut r = Risk::new(RiskConfig {
            reference_price: Some(10_000),
            ..RiskConfig::default()
        });
        // Only the two trading accounts quote: the trade leaves the anchor.
        rest(&mut r, 1, Side::Buy, 10_100, 1);
        rest(&mut r, 1, Side::Sell, 10_200, 1);
        rest(&mut r, 2, Side::Buy, 10_000, 1);
        r.on_trade(10_200, Some(1), Some(2));
        assert_eq!(r.last_trade, None);
        // A third account's bid alone is still not a two-sided book.
        rest(&mut r, 3, Side::Buy, 10_100, 1);
        r.on_trade(10_200, Some(1), Some(2));
        assert_eq!(r.last_trade, None);
        // Its ask, even at a level the traders share, makes it two-sided.
        rest(&mut r, 3, Side::Sell, 10_200, 1);
        r.on_trade(10_200, Some(1), Some(2));
        assert_eq!(r.last_trade.map(|(price, _)| price), Some(10_200));
    }

    #[test]
    fn the_collar_bounds_anchor_and_reference() {
        let mut r = Risk::new(RiskConfig {
            reference_price: Some(10_000),
            ..RiskConfig::default()
        });
        // Default collar 20%: 8,000..=12,000.
        r.last_trade = Some((13_000, Instant::now()));
        r.on_level(Side::Buy, 12_900, 1);
        assert_eq!(r.reference(), Some(12_000));
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(12_601), StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        r.on_level(Side::Sell, 13_100, 1);
        assert_eq!(
            r.reference(),
            Some(12_000),
            "a clamped mid stays inside too"
        );
        // A qualifying trade outside the collar cannot carry the anchor out.
        r.on_trade(12_600, Some(1), Some(2));
        assert_eq!(r.reference(), Some(12_000));
        r.on_level(Side::Buy, 12_900, 0);
        r.on_level(Side::Sell, 13_100, 0);
        r.on_level(Side::Buy, 7_000, 1);
        r.last_trade = Some((5_000, Instant::now()));
        assert_eq!(r.reference(), Some(8_000));
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(7_599), StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        // Without a configured reference the collar has no effect.
        r.config.reference_price = None;
        assert_eq!(r.reference(), Some(5_000));
    }

    #[test]
    fn trade_reference_expires_and_unqualified_trades_do_not_refresh_it() {
        let mut r = Risk::new(cfg());
        r.on_level(Side::Buy, 95, 1);
        r.on_level(Side::Sell, 105, 1);
        r.on_trade(105, Some(1), Some(2));
        let (_, traded_at) = r.last_trade.unwrap();

        r.on_trade(111, Some(1), Some(2)); // Outside the two-sided band.
        r.on_level(Side::Buy, 95, 0);
        r.on_level(Side::Sell, 106, 1);
        r.on_trade(106, Some(1), Some(2)); // Within the fallback band, but the book is one-sided.
        assert_eq!(r.last_trade, Some((105, traded_at)));

        // The age runs from the moment the book stopped being two-sided.
        let since = r.one_sided_since.unwrap();
        assert!(since >= traded_at);
        let ttl = Duration::from_secs(r.config.reference_trade_ttl_s);
        assert_eq!(
            r.recent_trade(since + ttl - Duration::from_nanos(1)),
            Some(105)
        );
        assert_eq!(r.recent_trade(since + ttl), None);

        // Two-sided again, the clock stops; one-sided again, it restarts.
        r.on_level(Side::Buy, 95, 1);
        assert_eq!(r.one_sided_since, None);
        r.on_level(Side::Buy, 95, 0);
        assert!(r.one_sided_since.unwrap() >= since);
    }

    #[test]
    fn config_validation_refuses_zero_width_bands() {
        assert!(RiskConfig::default().validate().is_ok());
        assert!(RiskConfig::disabled().validate().is_ok());
        let zero_floor = RiskConfig {
            price_band_ticks: 0,
            ..RiskConfig::default()
        };
        assert!(zero_floor.validate().is_err());
        let ticks_only = RiskConfig {
            price_band_bps: 0,
            price_band_ticks: 3,
            ..RiskConfig::disabled()
        };
        assert!(ticks_only.validate().is_ok());
        let no_collar = RiskConfig {
            reference_collar_bps: 0,
            ..RiskConfig::default()
        };
        assert!(no_collar.validate().is_err());
        let negative = RiskConfig {
            max_position: -1,
            ..RiskConfig::disabled()
        };
        assert!(negative.validate().is_err());
    }

    #[test]
    fn amends_check_raises_fully_and_reductions_for_a_new_price_or_past_the_limit() {
        let mut r = Risk::new(cfg());
        r.on_level(Side::Buy, 95, 1);
        r.on_level(Side::Sell, 105, 1); // reference 100, band 90..=110
        r.opened(1, Side::Buy, 150); // at the position limit
                                     // Reduction at the same price: only position is checked.
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(80), 100), None, 50),
            Ok(())
        );
        // Reduction to a new price: band and notional only.
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(95), 100), Some(89), 50),
            Err(Reason::PriceBand)
        );
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(95), 100), Some(96), 50),
            Ok(())
        );
        // Past the limit (a reduction raced fills, or one is in flight): no
        // amend at all until the exposure is back within it.
        r.hold(1, Side::Buy, 2);
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(95), 100), None, 50),
            Err(Reason::PositionLimit)
        );
        r.unhold(1, Side::Buy, 2);
        // Raise at the same, now out-of-band, price: band applies.
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(80), 10), None, 11),
            Err(Reason::PriceBand)
        );
        // Raise in band: size, then position.
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(100), 10), None, 101),
            Err(Reason::MaxOrderSize)
        );
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(100), 10), None, 11),
            Err(Reason::PositionLimit)
        );
        r.released(1, Side::Buy, 140); // open 10, room 140
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(100), 10), None, 100),
            Ok(())
        );
        // Raise past the notional (600 x 90 > 50,000) at the same price.
        let wide = Risk::new(RiskConfig {
            price_band_bps: 0,
            price_band_ticks: 0,
            ..cfg()
        });
        assert_eq!(
            wide.check_amend(1, Side::Buy, (Some(600), 10), None, 90),
            Err(Reason::MaxNotional)
        );
    }

    #[test]
    fn market_orders_are_banded_on_their_estimated_sweep() {
        let mut r = Risk::new(cfg());
        // Book: asks 100 x5, 105 x5, 120 x5. No trade, no bid: band anchored
        // at the best ask (100 +- 10).
        r.on_level(Side::Sell, 100, 5);
        r.on_level(Side::Sell, 105, 5);
        r.on_level(Side::Sell, 120, 5);
        assert_eq!(
            r.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 10),
            Ok(())
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 11),
            Err(Reason::PriceBand)
        );
        // Nothing to hit on the bid side: passes (the engine cancels it).
        assert_eq!(
            r.check_new(1, Side::Sell, (OrderKind::Market, StpMode::None), 99),
            Ok(())
        );
        // The opening reference takes precedence over a one-sided touch.
        r.config.reference_price = Some(90);
        assert_eq!(
            r.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        // Notional of a sweep: 5*100 + 5*105 = 1025 for 10 lots.
        let tight = RiskConfig {
            max_notional: 1_024,
            ..cfg()
        };
        let mut t = Risk::new(tight);
        t.on_level(Side::Sell, 100, 5);
        t.on_level(Side::Sell, 105, 5);
        assert_eq!(
            t.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 10),
            Err(Reason::MaxNotional)
        );
        assert_eq!(
            t.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 9),
            Ok(())
        );
    }

    #[test]
    fn market_orders_are_banded_on_every_level_they_reach() {
        let mut r = Risk::new(cfg());
        r.on_level(Side::Buy, 95, 1);
        r.on_level(Side::Sell, 100, 1);
        r.on_trade(100, Some(1), Some(2));
        r.on_level(Side::Buy, 95, 0); // one-sided book: reference 100, band 90..=110
        r.on_level(Side::Sell, 85, 1);
        assert_eq!(
            r.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 1),
            Err(Reason::PriceBand)
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (OrderKind::Market, StpMode::None), 2),
            Err(Reason::PriceBand)
        );
    }

    #[test]
    fn size_and_notional_limits() {
        let r = Risk::new(cfg());
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 101),
            Err(Reason::MaxOrderSize)
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(501), StpMode::None), 100),
            Err(Reason::MaxNotional)
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(500), StpMode::None), 100),
            Ok(())
        );
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(500), 100), None, 101),
            Err(Reason::MaxOrderSize)
        );
        assert_eq!(
            r.check_amend(1, Side::Buy, (Some(500), 100), Some(600), 100),
            Err(Reason::MaxNotional)
        );
    }

    #[test]
    fn exposure_counts_position_open_orders_and_held_amends() {
        let mut r = Risk::new(RiskConfig {
            max_notional: 0,
            price_band_bps: 0,
            price_band_ticks: 0,
            ..cfg()
        });
        r.opened(1, Side::Buy, 100);
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 51),
            Err(Reason::PositionLimit)
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 50),
            Ok(())
        );
        // The sell side is independent.
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(10), StpMode::None), 100),
            Ok(())
        );
        // A fill moves open quantity into the position: long exposure unchanged.
        r.filled(1, Side::Buy, 60);
        assert_eq!(
            r.view(1),
            Some(AccountView {
                position: 60,
                open_buy: 40,
                open_sell: 0
            })
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 51),
            Err(Reason::PositionLimit)
        );
        // Selling down a long position is room on the short side.
        assert_eq!(
            r.check_new(1, Side::Sell, (limit(10), StpMode::None), 100),
            Ok(())
        );
        r.released(1, Side::Buy, 40);
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 90),
            Ok(())
        );
        // An amend in flight to 81 lots holds 80.
        r.hold(1, Side::Buy, 81);
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 11),
            Err(Reason::PositionLimit)
        );
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 10),
            Ok(())
        );
        r.unhold(1, Side::Buy, 81);
        assert_eq!(
            r.check_new(1, Side::Buy, (limit(10), StpMode::None), 90),
            Ok(())
        );
        // Other accounts are unaffected.
        assert_eq!(
            r.check_new(2, Side::Buy, (limit(10), StpMode::None), 100),
            Ok(())
        );
    }

    #[test]
    fn closed_accounts_are_dropped_once_idle() {
        let mut r = Risk::new(cfg());
        r.opened(1, Side::Sell, 5);
        r.close(1);
        assert!(r.view(1).is_some(), "an order is still open");
        r.filled(1, Side::Sell, 2);
        r.released(1, Side::Sell, 3);
        assert_eq!(r.view(1), None);
    }

    #[test]
    fn disabled_config_passes_everything() {
        let mut r = Risk::new(RiskConfig::disabled());
        r.on_level(Side::Buy, 95, 1);
        r.on_level(Side::Sell, 105, 1);
        r.opened(1, Side::Buy, i64::MAX / 2);
        assert_eq!(
            r.check_new(
                1,
                Side::Buy,
                (limit(1_000_000_000), StpMode::None),
                1_000_000
            ),
            Ok(())
        );
    }
}

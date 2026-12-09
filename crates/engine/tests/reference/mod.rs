//! A deliberately naive reference matching engine, written from the "Matching
//! rules" section of `docs/PROTOCOL.md` rather than from either production book.
//! Comments below cite those rules (validation rules 1-4, then matching,
//! remainders, cancel and amend), and the "Self-trade prevention" rules of
//! ADR 0004.
//!
//! State is one flat `Vec` of resting orders, each stamped with an arrival
//! sequence number. Every question is answered by a linear scan: the best price
//! is the min/max over the opposite side, the next maker is the lowest sequence
//! number at that price, a level total is a sum over the matching orders. Nothing
//! is cached, so there is nothing to keep in sync.
//!
//! It also implements [`engine::Book`], so hand-written rule tests can run
//! against it next to the production books.
//!
//! Shared by the edge-case suite, the rule tests and the property tests. Not
//! every test binary uses every helper.

#![allow(dead_code)]

use engine::{
    AccountId, Book, CancelReason, Command, Depth, Event, InvariantViolation, LevelView, Limits,
    OrderId, OrderKind, OrderView, Price, Qty, RejectReason, RestingOrder, Side, StpMode,
};

/// One resting order of the reference book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefOrder {
    pub id: OrderId,
    pub side: Side,
    pub price: Price,
    pub qty: Qty,
    /// Arrival sequence number: lower is earlier in the queue.
    pub seq: u64,
    pub account: AccountId,
    /// The order's own self-trade mode, used if an amend makes it cross.
    pub stp: StpMode,
}

/// Who is trading as the aggressor, for self-trade prevention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub account: AccountId,
    pub stp: StpMode,
}

/// How one aggressor's pass over the book ended.
enum MatchEnd {
    /// Filled, out of crossing liquidity, or out of liquidity: `Qty` is left.
    Done(Qty),
    /// Self-trade prevention stopped it with `Qty` left; that is cancelled.
    SelfTrade(Qty),
}

/// The naive reference book. See the module docs for the rules.
#[derive(Debug, Clone, Default)]
pub struct ReferenceBook {
    orders: Vec<RefOrder>,
    next_seq: u64,
    limits: Limits,
}

impl ReferenceBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    // ------------------------------------------------------------------ queries

    /// All live orders in arrival order.
    pub fn orders(&self) -> Vec<RefOrder> {
        let mut all = self.orders.clone();
        all.sort_by_key(|o| o.seq);
        all
    }

    pub fn order_count(&self) -> usize {
        self.orders.len()
    }

    pub fn order(&self, id: OrderId) -> Option<OrderView> {
        self.find(id).map(|i| view(&self.orders[i]))
    }

    /// Orders at one level, earliest arrival first.
    pub fn queue(&self, side: Side, price: Price) -> Vec<OrderView> {
        let mut level: Vec<RefOrder> = self
            .orders
            .iter()
            .copied()
            .filter(|o| o.side == side && o.price == price)
            .collect();
        level.sort_by_key(|o| o.seq);
        level.iter().map(view).collect()
    }

    /// Sum of open quantity at one level (zero when the level is empty).
    pub fn level_total(&self, side: Side, price: Price) -> Qty {
        Qty(self
            .orders
            .iter()
            .filter(|o| o.side == side && o.price == price)
            .map(|o| o.qty.0)
            .sum())
    }

    /// Sum of open quantity on one side.
    pub fn side_total(&self, side: Side) -> i128 {
        self.orders
            .iter()
            .filter(|o| o.side == side)
            .map(|o| i128::from(o.qty.0))
            .sum()
    }

    /// Best price on one side: highest bid or lowest ask.
    pub fn best_price(&self, side: Side) -> Option<Price> {
        let prices = self
            .orders
            .iter()
            .filter(|o| o.side == side)
            .map(|o| o.price);
        match side {
            Side::Buy => prices.max(),
            Side::Sell => prices.min(),
        }
    }

    pub fn best_bid(&self) -> Option<LevelView> {
        self.best_price(Side::Buy)
            .map(|p| self.level_view(Side::Buy, p))
    }

    pub fn best_ask(&self) -> Option<LevelView> {
        self.best_price(Side::Sell)
            .map(|p| self.level_view(Side::Sell, p))
    }

    /// Up to `levels` levels per side, best first.
    pub fn depth(&self, levels: usize) -> Depth {
        Depth {
            bids: self.levels(Side::Buy).into_iter().take(levels).collect(),
            asks: self.levels(Side::Sell).into_iter().take(levels).collect(),
        }
    }

    /// The reference's own invariants: positive sizes and prices, unique ids and
    /// sequence numbers, and an uncrossed book.
    pub fn check_invariants(&self) -> Result<(), String> {
        for (i, o) in self.orders.iter().enumerate() {
            if o.qty.0 <= 0 || o.price.0 <= 0 {
                return Err(format!("non-positive order {o:?}"));
            }
            if self.orders[..i]
                .iter()
                .any(|p| p.id == o.id || p.seq == o.seq)
            {
                return Err(format!("duplicate id or seq for {o:?}"));
            }
        }
        if let (Some(bid), Some(ask)) = (self.best_price(Side::Buy), self.best_price(Side::Sell)) {
            if bid >= ask {
                return Err(format!("crossed: bid {} >= ask {}", bid.0, ask.0));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ commands

    pub fn process(&mut self, cmd: Command, out: &mut Vec<Event>) {
        match cmd {
            Command::NewOrder {
                id,
                side,
                kind,
                qty,
                account,
                stp,
            } => self.new_order(id, side, kind, qty, Owner { account, stp }, out),
            Command::Cancel { id } => self.cancel(id, out),
            Command::Amend {
                id,
                new_price,
                new_qty,
            } => self.amend(id, new_price, new_qty, out),
        }
    }

    fn new_order(
        &mut self,
        id: OrderId,
        side: Side,
        kind: OrderKind,
        qty: Qty,
        owner: Owner,
        out: &mut Vec<Event>,
    ) {
        let limit = match kind {
            OrderKind::Limit { price } => Some(price),
            OrderKind::Market => None,
        };
        let request = Request {
            id_is_live: self.find(id).is_some(),
            id_must_be_live: false,
            qty,
            price: limit,
            // Rule 4 applies to limit orders only, at the limit price.
            level: limit.map(|p| (side, p, Qty(0))),
        };
        if let Some(reason) = self.validate(request) {
            return out.push(rejected(id, reason));
        }

        out.push(Event::Accepted {
            id,
            side,
            kind,
            qty,
        });
        match self.match_against_book(id, side, limit, qty, owner, out) {
            MatchEnd::SelfTrade(remaining) => out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            }),
            MatchEnd::Done(remaining) if remaining.0 > 0 => match limit {
                Some(price) => self.rest(id, side, price, remaining, owner, out),
                None => out.push(Event::Cancelled {
                    id,
                    remaining,
                    reason: CancelReason::NoLiquidity,
                }),
            },
            MatchEnd::Done(_) => {}
        }
    }

    fn cancel(&mut self, id: OrderId, out: &mut Vec<Event>) {
        let Some(i) = self.find(id) else {
            return out.push(rejected(id, RejectReason::UnknownId));
        };
        let order = self.remove(i, out);
        out.push(Event::Cancelled {
            id,
            remaining: order.qty,
            reason: CancelReason::UserRequested,
        });
    }

    fn amend(&mut self, id: OrderId, new_price: Option<Price>, new_qty: Qty, out: &mut Vec<Event>) {
        let found = self.find(id);
        let current = found.map(|i| self.orders[i]);
        let request = Request {
            id_is_live: found.is_some(),
            id_must_be_live: true,
            qty: new_qty,
            price: new_price,
            // Rule 4 at the target price; at an unchanged price the order's own
            // size leaves the level first.
            level: current.map(|o| {
                let target = new_price.unwrap_or(o.price);
                let leaving = if target == o.price { o.qty } else { Qty(0) };
                (o.side, target, leaving)
            }),
        };
        if let Some(reason) = self.validate(request) {
            return out.push(rejected(id, reason));
        }
        let (Some(i), Some(order)) = (found, current) else {
            unreachable!("rule 1 rejects amends of ids that are not live");
        };
        let price = new_price.unwrap_or(order.price);

        if price == order.price {
            // Amend at the same price: lower keeps priority, equal is a no-op
            // that keeps priority, higher moves the order to the tail.
            if new_qty < order.qty {
                self.orders[i].qty = new_qty;
                out.push(amended(order, new_qty, true));
                out.push(self.delta(order.side, price));
            } else if new_qty == order.qty {
                out.push(amended(order, new_qty, true));
            } else {
                self.orders[i].qty = new_qty;
                self.orders[i].seq = self.take_seq();
                out.push(amended(order, new_qty, false));
                out.push(self.delta(order.side, price));
            }
            return;
        }

        // Amend to a new price: leave the old level, then act as a new limit order.
        out.push(Event::Amended {
            id,
            side: order.side,
            price,
            qty: new_qty,
            priority_kept: false,
        });
        // The amended order is the aggressor, under its own account and mode.
        self.remove(i, out);
        let owner = Owner {
            account: order.account,
            stp: order.stp,
        };
        match self.match_against_book(id, order.side, Some(price), new_qty, owner, out) {
            MatchEnd::SelfTrade(remaining) => out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            }),
            MatchEnd::Done(remaining) if remaining.0 > 0 => {
                self.rest(id, order.side, price, remaining, owner, out);
            }
            MatchEnd::Done(_) => {}
        }
    }

    // ------------------------------------------------------------------ helpers

    /// Validation rules 1-4, in order; the first that fails names the reject.
    fn validate(&self, r: Request) -> Option<RejectReason> {
        // 1. Id.
        if r.id_must_be_live && !r.id_is_live {
            return Some(RejectReason::UnknownId);
        }
        if !r.id_must_be_live && r.id_is_live {
            return Some(RejectReason::DuplicateId);
        }
        // 2. Quantity.
        if r.qty.0 <= 0 {
            return Some(RejectReason::NonPositiveQty);
        }
        if r.qty.0 > self.limits.max_qty.0 {
            return Some(RejectReason::QtyTooLarge);
        }
        // 3. Price, when one is given.
        if let Some(price) = r.price {
            if price.0 <= 0 {
                return Some(RejectReason::NonPositivePrice);
            }
            if price.0 > self.limits.max_price.0 {
                return Some(RejectReason::PriceOutOfRange);
            }
        }
        // 4. Level headroom for the full quantity, before any matching.
        if let Some((side, price, leaving)) = r.level {
            let total = i128::from(self.level_total(side, price).0);
            if total - i128::from(leaving.0) + i128::from(r.qty.0) > i128::from(i64::MAX) {
                return Some(RejectReason::QtyTooLarge);
            }
        }
        None
    }

    /// Trade `qty` against the opposite side; reports what is left unfilled and
    /// whether self-trade prevention stopped the aggressor.
    fn match_against_book(
        &mut self,
        taker: OrderId,
        side: Side,
        limit: Option<Price>,
        mut qty: Qty,
        owner: Owner,
        out: &mut Vec<Event>,
    ) -> MatchEnd {
        let maker_side = side.opposite();
        while qty.0 > 0 {
            let Some(price) = self.best_price(maker_side) else {
                break;
            };
            let crosses = match (limit, side) {
                (None, _) => true,
                (Some(limit), Side::Buy) => price <= limit,
                (Some(limit), Side::Sell) => price >= limit,
            };
            if !crosses {
                break;
            }
            let before = self.level_total(maker_side, price);
            let mut stopped = false;
            while qty.0 > 0 {
                let Some(i) = self.earliest_at(maker_side, price) else {
                    break;
                };
                // Self-trade prevention: the aggressor's mode decides, and only
                // when the next maker belongs to the aggressor's account.
                if self.orders[i].account == owner.account {
                    let (cancel_maker, stop) = match owner.stp {
                        StpMode::None => (false, false),
                        StpMode::CancelNewest => (false, true),
                        StpMode::CancelOldest => (true, false),
                        StpMode::CancelBoth => (true, true),
                    };
                    if cancel_maker {
                        let maker = self.orders.remove(i);
                        out.push(Event::Cancelled {
                            id: maker.id,
                            remaining: maker.qty,
                            reason: CancelReason::SelfTrade,
                        });
                    }
                    if stop {
                        stopped = true;
                        break;
                    }
                    if cancel_maker {
                        continue;
                    }
                }
                let fill = Qty(qty.0.min(self.orders[i].qty.0));
                self.orders[i].qty.0 -= fill.0;
                qty.0 -= fill.0;
                out.push(Event::Trade {
                    maker_id: self.orders[i].id,
                    taker_id: taker,
                    price,
                    qty: fill,
                    aggressor: side,
                });
                if self.orders[i].qty.0 == 0 {
                    self.orders.remove(i);
                }
            }
            // One delta per level the aggressor changed; a level it stopped at
            // without touching (its first maker was its own) gets none.
            let untouched = stopped_unchanged(stopped, before, self.level_total(maker_side, price));
            if !untouched {
                out.push(self.delta(maker_side, price));
            }
            if stopped {
                return MatchEnd::SelfTrade(qty);
            }
        }
        MatchEnd::Done(qty)
    }

    fn rest(
        &mut self,
        id: OrderId,
        side: Side,
        price: Price,
        qty: Qty,
        owner: Owner,
        out: &mut Vec<Event>,
    ) {
        let seq = self.take_seq();
        self.orders.push(RefOrder {
            id,
            side,
            price,
            qty,
            seq,
            account: owner.account,
            stp: owner.stp,
        });
        out.push(self.delta(side, price));
    }

    fn remove(&mut self, i: usize, out: &mut Vec<Event>) -> RefOrder {
        let order = self.orders.remove(i);
        out.push(self.delta(order.side, order.price));
        order
    }

    fn find(&self, id: OrderId) -> Option<usize> {
        self.orders.iter().position(|o| o.id == id)
    }

    fn earliest_at(&self, side: Side, price: Price) -> Option<usize> {
        self.orders
            .iter()
            .enumerate()
            .filter(|(_, o)| o.side == side && o.price == price)
            .min_by_key(|(_, o)| o.seq)
            .map(|(i, _)| i)
    }

    fn take_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn delta(&self, side: Side, price: Price) -> Event {
        Event::BookDelta {
            side,
            price,
            qty: self.level_total(side, price),
        }
    }

    fn level_view(&self, side: Side, price: Price) -> LevelView {
        LevelView {
            price,
            qty: self.level_total(side, price),
            orders: self
                .orders
                .iter()
                .filter(|o| o.side == side && o.price == price)
                .count(),
        }
    }

    /// Every level of one side, best first.
    fn levels(&self, side: Side) -> Vec<LevelView> {
        let mut prices: Vec<Price> = self
            .orders
            .iter()
            .filter(|o| o.side == side)
            .map(|o| o.price)
            .collect();
        prices.sort_unstable();
        prices.dedup();
        if side == Side::Buy {
            prices.reverse();
        }
        prices
            .into_iter()
            .map(|p| self.level_view(side, p))
            .collect()
    }
}

/// True when the aggressor stopped at a level whose total it did not change.
/// Every other visited level changed: a trade or a cancelled maker took
/// quantity out of it.
fn stopped_unchanged(stopped: bool, before: Qty, after: Qty) -> bool {
    stopped && before == after
}

fn view(o: &RefOrder) -> OrderView {
    OrderView {
        id: o.id,
        side: o.side,
        price: o.price,
        qty: o.qty,
    }
}

/// What validation needs to know about one command.
#[derive(Clone, Copy)]
struct Request {
    id_is_live: bool,
    /// True for cancel and amend, false for a new order.
    id_must_be_live: bool,
    qty: Qty,
    price: Option<Price>,
    /// Own-side level the order would join: side, price, and the order's own
    /// size already counted in it.
    level: Option<(Side, Price, Qty)>,
}

fn amended(order: RefOrder, qty: Qty, priority_kept: bool) -> Event {
    Event::Amended {
        id: order.id,
        side: order.side,
        price: order.price,
        qty,
        priority_kept,
    }
}

fn rejected(id: OrderId, reason: RejectReason) -> Event {
    Event::Rejected { id, reason }
}

impl Book for ReferenceBook {
    fn with_limits(limits: Limits) -> Self {
        ReferenceBook::with_limits(limits)
    }
    fn limits(&self) -> Limits {
        self.limits
    }
    fn process(&mut self, cmd: Command, out: &mut Vec<Event>) {
        ReferenceBook::process(self, cmd, out);
    }
    fn best_bid(&self) -> Option<LevelView> {
        ReferenceBook::best_bid(self)
    }
    fn best_ask(&self) -> Option<LevelView> {
        ReferenceBook::best_ask(self)
    }
    fn depth(&self, levels: usize) -> Depth {
        ReferenceBook::depth(self, levels)
    }
    fn order(&self, id: OrderId) -> Option<OrderView> {
        ReferenceBook::order(self, id)
    }
    fn queue(&self, side: Side, price: Price) -> Vec<OrderView> {
        ReferenceBook::queue(self, side, price)
    }
    fn order_count(&self) -> usize {
        self.orders.len()
    }
    fn resting_orders(&self) -> Vec<RestingOrder> {
        // Bids best (highest) first, then asks best (lowest) first; arrival
        // order within a price.
        let mut all = self.orders.clone();
        all.sort_by_key(|o| match o.side {
            Side::Buy => (0, -o.price.0, o.seq),
            Side::Sell => (1, o.price.0, o.seq),
        });
        all.iter()
            .map(|o| RestingOrder {
                id: o.id,
                side: o.side,
                price: o.price,
                qty: o.qty,
                account: o.account,
                stp: o.stp,
            })
            .collect()
    }
    fn check_invariants(&self) -> Result<(), InvariantViolation> {
        ReferenceBook::check_invariants(self).map_err(InvariantViolation)
    }
}

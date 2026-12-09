//! Baseline order book: the readable reference implementation.
//!
//! Layout: one `BTreeMap<Price, Level>` per side, each [`Level`] a FIFO
//! `VecDeque` with a cached aggregate quantity, and a `HashMap` index from order id
//! to its (side, price) location. The index is only ever used for lookups, so its
//! iteration order never reaches the output.

use std::collections::{BTreeMap, HashMap, VecDeque};

use super::{reject, Depth, InvariantViolation, LevelView, Limits, OrderView, RestingOrder};
use crate::messages::{CancelReason, Command, Event, RejectReason};
use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueuedOrder {
    id: OrderId,
    qty: Qty,
    account: AccountId,
    /// Applies when this order is amended into a crossing price.
    stp: StpMode,
}

/// FIFO queue of resting orders at one price, with its cached total.
#[derive(Debug, Default)]
struct Level {
    orders: VecDeque<QueuedOrder>,
    total: Qty,
}

impl Level {
    fn push_back(&mut self, order: QueuedOrder) {
        self.total = self
            .total
            .checked_add(order.qty)
            .expect("level headroom is checked before an order rests");
        self.orders.push_back(order);
    }

    fn position(&self, id: OrderId) -> Option<usize> {
        self.orders.iter().position(|o| o.id == id)
    }

    fn remove_at(&mut self, pos: usize) -> QueuedOrder {
        let order = self
            .orders
            .remove(pos)
            .expect("position comes from Level::position");
        self.total -= order.qty;
        order
    }
}

/// The incoming side of a match: a new order, or an amended one re-entering.
#[derive(Debug, Clone, Copy)]
struct Taker {
    id: OrderId,
    side: Side,
    account: AccountId,
    stp: StpMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Location {
    side: Side,
    price: Price,
}

/// Baseline single-symbol order book (`BTreeMap` levels, `VecDeque` queues).
#[derive(Debug, Default)]
pub struct BaselineBook {
    bids: BTreeMap<Price, Level>,
    asks: BTreeMap<Price, Level>,
    index: HashMap<OrderId, Location>,
    limits: Limits,
}

impl BaselineBook {
    /// An empty book with [`Limits::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty book enforcing the given input limits.
    #[must_use]
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// The input limits this book enforces.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Apply one command and append the resulting events to `out`.
    ///
    /// Pure and deterministic: no clock, no randomness, and output order depends
    /// only on the command sequence. In debug builds every call ends with
    /// [`BaselineBook::check_invariants`].
    pub fn process(&mut self, cmd: Command, out: &mut Vec<Event>) {
        match cmd {
            Command::NewOrder {
                id,
                side,
                kind,
                qty,
                account,
                stp,
            } => self.new_order(
                Taker {
                    id,
                    side,
                    account,
                    stp,
                },
                kind,
                qty,
                out,
            ),
            Command::Cancel { id } => self.cancel(id, out),
            Command::Amend {
                id,
                new_price,
                new_qty,
            } => self.amend(id, new_price, new_qty, out),
        }

        #[cfg(debug_assertions)]
        if let Err(err) = self.check_invariants() {
            panic!("order book invariant violated after {cmd:?}: {err}");
        }
    }

    // ---------------------------------------------------------------- read API

    /// Highest bid level, if any.
    #[must_use]
    pub fn best_bid(&self) -> Option<LevelView> {
        self.bids.iter().next_back().map(level_view)
    }

    /// Lowest ask level, if any.
    #[must_use]
    pub fn best_ask(&self) -> Option<LevelView> {
        self.asks.iter().next().map(level_view)
    }

    /// Up to `levels` price levels per side, best price first.
    #[must_use]
    pub fn depth(&self, levels: usize) -> Depth {
        Depth {
            bids: self
                .bids
                .iter()
                .rev()
                .take(levels)
                .map(level_view)
                .collect(),
            asks: self.asks.iter().take(levels).map(level_view).collect(),
        }
    }

    /// The live order with this id, if any.
    #[must_use]
    pub fn order(&self, id: OrderId) -> Option<OrderView> {
        let loc = self.index.get(&id)?;
        let level = self.side(loc.side).get(&loc.price)?;
        let order = level.orders.iter().find(|o| o.id == id)?;
        Some(OrderView {
            id,
            side: loc.side,
            price: loc.price,
            qty: order.qty,
        })
    }

    /// Orders queued at one price level, in time priority (front first).
    #[must_use]
    pub fn queue(&self, side: Side, price: Price) -> Vec<OrderView> {
        self.side(side)
            .get(&price)
            .map(|level| {
                level
                    .orders
                    .iter()
                    .map(|o| OrderView {
                        id: o.id,
                        side,
                        price,
                        qty: o.qty,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every resting order in priority order: bids best price first, then
    /// asks best price first, each level front to back (see
    /// [`Book::resting_orders`](super::Book::resting_orders)).
    #[must_use]
    pub fn resting_orders(&self) -> Vec<RestingOrder> {
        let mut out = Vec::with_capacity(self.index.len());
        let mut push = |side: Side, price: Price, level: &Level| {
            out.extend(level.orders.iter().map(|o| RestingOrder {
                id: o.id,
                side,
                price,
                qty: o.qty,
                account: o.account,
                stp: o.stp,
            }));
        };
        for (&price, level) in self.bids.iter().rev() {
            push(Side::Buy, price, level);
        }
        for (&price, level) in &self.asks {
            push(Side::Sell, price, level);
        }
        out
    }

    /// Number of live resting orders.
    #[must_use]
    pub fn order_count(&self) -> usize {
        self.index.len()
    }

    /// True when no order rests on either side.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Verify the structural invariants of the book.
    ///
    /// - the book is not crossed: best bid < best ask when both exist;
    /// - no level is empty, and every level total equals the sum of its orders;
    /// - every resting order has a positive quantity and a positive price;
    /// - the id index and the levels describe exactly the same set of orders.
    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        if let (Some(bid), Some(ask)) = (self.bids.keys().next_back(), self.asks.keys().next()) {
            if bid >= ask {
                return Err(InvariantViolation(format!(
                    "crossed book: best bid {} >= best ask {}",
                    bid.0, ask.0
                )));
            }
        }

        let mut resting = 0usize;
        for (side, levels) in [(Side::Buy, &self.bids), (Side::Sell, &self.asks)] {
            for (price, level) in levels {
                if price.0 <= 0 {
                    return Err(InvariantViolation(format!(
                        "{side:?} level at non-positive price {}",
                        price.0
                    )));
                }
                if level.orders.is_empty() {
                    return Err(InvariantViolation(format!(
                        "empty {side:?} level at {}",
                        price.0
                    )));
                }
                let mut sum = Qty::ZERO;
                for order in &level.orders {
                    if !order.qty.is_positive() {
                        return Err(InvariantViolation(format!(
                            "order {} has non-positive qty {}",
                            order.id.0, order.qty.0
                        )));
                    }
                    let expected = Location {
                        side,
                        price: *price,
                    };
                    if self.index.get(&order.id) != Some(&expected) {
                        return Err(InvariantViolation(format!(
                            "order {} at {side:?} {} is missing or misplaced in the index",
                            order.id.0, price.0
                        )));
                    }
                    sum = sum.checked_add(order.qty).ok_or_else(|| {
                        InvariantViolation(format!(
                            "{side:?} level {} sum of orders overflows",
                            price.0
                        ))
                    })?;
                    resting += 1;
                }
                if sum != level.total {
                    return Err(InvariantViolation(format!(
                        "{side:?} level {} total {} != sum of orders {}",
                        price.0, level.total.0, sum.0
                    )));
                }
            }
        }

        if resting != self.index.len() {
            return Err(InvariantViolation(format!(
                "index holds {} ids but levels hold {resting} orders",
                self.index.len()
            )));
        }
        Ok(())
    }

    // ---------------------------------------------------------------- commands

    fn new_order(&mut self, taker: Taker, kind: OrderKind, qty: Qty, out: &mut Vec<Event>) {
        let Taker { id, side, .. } = taker;
        if self.index.contains_key(&id) {
            return reject(id, RejectReason::DuplicateId, out);
        }
        let limit = match kind {
            OrderKind::Limit { price } => Some(price),
            OrderKind::Market => None,
        };
        // The own-side level is untouched by matching, so if the full quantity
        // fits there, any remainder will too.
        let checked = self.check_input(qty, limit).and_then(|()| match limit {
            Some(price) => self.check_headroom(side, price, Qty::ZERO, qty),
            None => Ok(()),
        });
        if let Err(reason) = checked {
            return reject(id, reason, out);
        }

        out.push(Event::Accepted {
            id,
            side,
            kind,
            qty,
        });
        let (remaining, stopped) = self.match_incoming(taker, limit, qty, out);
        if stopped {
            out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            });
        } else if remaining.is_positive() {
            match limit {
                Some(price) => self.rest(taker, price, remaining, out),
                None => out.push(Event::Cancelled {
                    id,
                    remaining,
                    reason: CancelReason::NoLiquidity,
                }),
            }
        }
    }

    fn cancel(&mut self, id: OrderId, out: &mut Vec<Event>) {
        match self.remove_resting(id, out) {
            Some((_, order)) => out.push(Event::Cancelled {
                id,
                remaining: order.qty,
                reason: CancelReason::UserRequested,
            }),
            None => reject(id, RejectReason::UnknownId, out),
        }
    }

    fn amend(&mut self, id: OrderId, new_price: Option<Price>, new_qty: Qty, out: &mut Vec<Event>) {
        let Some(loc) = self.index.get(&id).copied() else {
            return reject(id, RejectReason::UnknownId, out);
        };
        let price = new_price.unwrap_or(loc.price);
        let checked = self.check_input(new_qty, new_price).and_then(|()| {
            // At the same price the order's current size leaves the level first.
            let leaving = if price == loc.price {
                self.order(id).map_or(Qty::ZERO, |o| o.qty)
            } else {
                Qty::ZERO
            };
            self.check_headroom(loc.side, price, leaving, new_qty)
        });
        if let Err(reason) = checked {
            return reject(id, reason, out);
        }

        if price == loc.price {
            // Same price: the order cannot cross, it only changes size in place
            // (priority kept) or moves to the tail of its own level.
            let level = self
                .side_mut(loc.side)
                .get_mut(&loc.price)
                .expect("indexed order has a level");
            let pos = level.position(id).expect("indexed order is in its level");
            let current = level.orders[pos].qty;
            let priority_kept = new_qty <= current;
            if priority_kept {
                level.orders[pos].qty = new_qty;
                level.total -= current - new_qty;
            } else {
                let order = level.remove_at(pos);
                level.push_back(QueuedOrder {
                    qty: new_qty,
                    ..order
                });
            }
            let total = level.total;
            out.push(Event::Amended {
                id,
                side: loc.side,
                price,
                qty: new_qty,
                priority_kept,
            });
            if new_qty != current {
                out.push(Event::BookDelta {
                    side: loc.side,
                    price,
                    qty: total,
                });
            }
            return;
        }

        // New price: leave the old level, then behave like a fresh limit order.
        out.push(Event::Amended {
            id,
            side: loc.side,
            price,
            qty: new_qty,
            priority_kept: false,
        });
        let (_, order) = self
            .remove_resting(id, out)
            .expect("the order was found above");
        let taker = Taker {
            id,
            side: loc.side,
            account: order.account,
            stp: order.stp,
        };
        let (remaining, stopped) = self.match_incoming(taker, Some(price), new_qty, out);
        if stopped {
            out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            });
        } else if remaining.is_positive() {
            self.rest(taker, price, remaining, out);
        }
    }

    // ---------------------------------------------------------------- internals

    /// Validate a quantity and an optional limit price against [`Limits`].
    fn check_input(&self, qty: Qty, price: Option<Price>) -> Result<(), RejectReason> {
        self.limits.check(qty, price)
    }

    /// Ensure the level at `price` can absorb `adding` after `leaving` is taken
    /// out of it without its total overflowing.
    fn check_headroom(
        &self,
        side: Side,
        price: Price,
        leaving: Qty,
        adding: Qty,
    ) -> Result<(), RejectReason> {
        let total = self.side(side).get(&price).map_or(Qty::ZERO, |l| l.total);
        (total - leaving)
            .checked_add(adding)
            .map(|_| ())
            .ok_or(RejectReason::QtyTooLarge)
    }

    /// Match an incoming order against the opposite side until it is filled or
    /// the best opposite price no longer satisfies `limit` (`None` = market).
    /// Returns the unfilled quantity, and `true` when self-trade prevention
    /// stopped the order (its remainder must then be cancelled, not rested).
    fn match_incoming(
        &mut self,
        taker: Taker,
        limit: Option<Price>,
        mut qty: Qty,
        out: &mut Vec<Event>,
    ) -> (Qty, bool) {
        let Taker {
            id: taker_id,
            side,
            account,
            stp,
        } = taker;
        let maker_side = side.opposite();
        let (book, index) = match maker_side {
            Side::Buy => (&mut self.bids, &mut self.index),
            Side::Sell => (&mut self.asks, &mut self.index),
        };

        while qty.is_positive() {
            let best = match maker_side {
                Side::Sell => book.first_entry(),
                Side::Buy => book.last_entry(),
            };
            let Some(mut entry) = best else { break };
            let price = *entry.key();
            let crosses = match (limit, side) {
                (None, _) => true,
                (Some(limit), Side::Buy) => price <= limit,
                (Some(limit), Side::Sell) => price >= limit,
            };
            if !crosses {
                break;
            }

            let level = entry.get_mut();
            let mut changed = false;
            let mut stopped = false;
            while qty.is_positive() {
                let Some(maker) = level.orders.front_mut() else {
                    break;
                };
                if stp != StpMode::None && maker.account == account {
                    if stp != StpMode::CancelNewest {
                        let maker = level.remove_at(0);
                        index.remove(&maker.id);
                        out.push(Event::Cancelled {
                            id: maker.id,
                            remaining: maker.qty,
                            reason: CancelReason::SelfTrade,
                        });
                        changed = true;
                    }
                    if stp != StpMode::CancelOldest {
                        stopped = true;
                        break;
                    }
                    continue;
                }
                changed = true;
                let fill = qty.min(maker.qty);
                maker.qty -= fill;
                level.total -= fill;
                qty -= fill;
                out.push(Event::Trade {
                    maker_id: maker.id,
                    taker_id,
                    price,
                    qty: fill,
                    aggressor: side,
                });
                if !maker.qty.is_positive() {
                    let maker_id = maker.id;
                    level.orders.pop_front();
                    index.remove(&maker_id);
                }
            }

            // A level left untouched (stopped at its first order) gets no delta.
            if changed {
                out.push(Event::BookDelta {
                    side: maker_side,
                    price,
                    qty: level.total,
                });
            }
            if level.orders.is_empty() {
                entry.remove();
            }
            if stopped {
                return (qty, true);
            }
        }
        (qty, false)
    }

    /// Append an order to the tail of its level and publish the new level total.
    fn rest(&mut self, taker: Taker, price: Price, qty: Qty, out: &mut Vec<Event>) {
        let Taker {
            id,
            side,
            account,
            stp,
        } = taker;
        let level = self.side_mut(side).entry(price).or_default();
        level.push_back(QueuedOrder {
            id,
            qty,
            account,
            stp,
        });
        let total = level.total;
        self.index.insert(id, Location { side, price });
        out.push(Event::BookDelta {
            side,
            price,
            qty: total,
        });
    }

    /// Remove a resting order, publishing its level's new total. Returns `None`
    /// when the id is not live.
    fn remove_resting(
        &mut self,
        id: OrderId,
        out: &mut Vec<Event>,
    ) -> Option<(Location, QueuedOrder)> {
        let loc = self.index.remove(&id)?;
        let levels = self.side_mut(loc.side);
        let level = levels
            .get_mut(&loc.price)
            .expect("indexed order has a level");
        let pos = level.position(id).expect("indexed order is in its level");
        let order = level.remove_at(pos);
        let total = level.total;
        if level.orders.is_empty() {
            levels.remove(&loc.price);
        }
        out.push(Event::BookDelta {
            side: loc.side,
            price: loc.price,
            qty: total,
        });
        Some((loc, order))
    }

    fn side(&self, side: Side) -> &BTreeMap<Price, Level> {
        match side {
            Side::Buy => &self.bids,
            Side::Sell => &self.asks,
        }
    }

    fn side_mut(&mut self, side: Side) -> &mut BTreeMap<Price, Level> {
        match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        }
    }
}

fn level_view((price, level): (&Price, &Level)) -> LevelView {
    LevelView {
        price: *price,
        qty: level.total,
        orders: level.orders.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book_with_bid() -> BaselineBook {
        let mut book = BaselineBook::new();
        let mut out = Vec::new();
        book.process(
            Command::NewOrder {
                id: OrderId(1),
                side: Side::Buy,
                kind: OrderKind::Limit { price: Price(100) },
                qty: Qty(5),
                account: AccountId(0),
                stp: StpMode::None,
            },
            &mut out,
        );
        book
    }

    #[test]
    fn invariant_checker_accepts_valid_book() {
        assert_eq!(book_with_bid().check_invariants(), Ok(()));
        assert_eq!(BaselineBook::new().check_invariants(), Ok(()));
    }

    #[test]
    fn invariant_checker_detects_wrong_level_total() {
        let mut book = book_with_bid();
        book.bids.get_mut(&Price(100)).unwrap().total = Qty(4);
        assert!(book.check_invariants().is_err());
    }

    #[test]
    fn invariant_checker_detects_empty_level() {
        let mut book = BaselineBook::new();
        book.asks.insert(Price(101), Level::default());
        assert!(book.check_invariants().is_err());
    }

    #[test]
    fn invariant_checker_detects_crossed_book() {
        let mut book = book_with_bid();
        let mut level = Level::default();
        level.push_back(QueuedOrder {
            id: OrderId(2),
            qty: Qty(1),
            account: AccountId(0),
            stp: StpMode::None,
        });
        book.asks.insert(Price(99), level);
        book.index.insert(
            OrderId(2),
            Location {
                side: Side::Sell,
                price: Price(99),
            },
        );
        assert!(book.check_invariants().is_err());
    }

    #[test]
    fn invariant_checker_detects_stale_index_entry() {
        let mut book = book_with_bid();
        book.index.insert(
            OrderId(9),
            Location {
                side: Side::Buy,
                price: Price(100),
            },
        );
        assert!(book.check_invariants().is_err());
    }
}

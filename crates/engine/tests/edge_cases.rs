//! Edge-case tests and a differential check against a
//! deliberately naive reference model of price-time priority matching.

use std::panic::{catch_unwind, AssertUnwindSafe};

use engine::{
    CancelReason, Command, Event, OrderBook, OrderId, OrderKind, Price, Qty, RejectReason, Side,
};

const BUY: Side = Side::Buy;
const SELL: Side = Side::Sell;

fn limit(id: u64, side: Side, price: i64, qty: i64) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Limit {
            price: Price(price),
        },
        qty: Qty(qty),
    }
}

fn market(id: u64, side: Side, qty: i64) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Market,
        qty: Qty(qty),
    }
}

fn cancel(id: u64) -> Command {
    Command::Cancel { id: OrderId(id) }
}

fn amend(id: u64, new_price: Option<i64>, new_qty: i64) -> Command {
    Command::Amend {
        id: OrderId(id),
        new_price: new_price.map(Price),
        new_qty: Qty(new_qty),
    }
}

fn trade(maker: u64, taker: u64, price: i64, qty: i64, aggressor: Side) -> Event {
    Event::Trade {
        maker_id: OrderId(maker),
        taker_id: OrderId(taker),
        price: Price(price),
        qty: Qty(qty),
        aggressor,
    }
}

fn delta(side: Side, price: i64, qty: i64) -> Event {
    Event::BookDelta {
        side,
        price: Price(price),
        qty: Qty(qty),
    }
}

fn amended(id: u64, side: Side, price: i64, qty: i64, priority_kept: bool) -> Event {
    Event::Amended {
        id: OrderId(id),
        side,
        price: Price(price),
        qty: Qty(qty),
        priority_kept,
    }
}

fn rejected(id: u64, reason: RejectReason) -> Event {
    Event::Rejected {
        id: OrderId(id),
        reason,
    }
}

fn run(book: &mut OrderBook, cmd: Command) -> Vec<Event> {
    let mut out = Vec::new();
    book.process(cmd, &mut out);
    book.check_invariants().expect("invariants hold");
    out
}

fn book_with(cmds: &[Command]) -> OrderBook {
    let mut book = OrderBook::new();
    for &cmd in cmds {
        run(&mut book, cmd);
    }
    book
}

fn queue_ids(book: &OrderBook, side: Side, price: i64) -> Vec<u64> {
    book.queue(side, Price(price))
        .iter()
        .map(|o| o.id.0)
        .collect()
}

// ------------------------------------------------------------------ amend edges

#[test]
fn amend_to_identical_values_keeps_priority_and_emits_no_delta() {
    let mut book = book_with(&[limit(1, BUY, 100, 5), limit(2, BUY, 100, 3)]);
    let ev = run(&mut book, amend(1, Some(100), 5));
    assert_eq!(ev, vec![amended(1, BUY, 100, 5, true)]);
    assert_eq!(queue_ids(&book, BUY, 100), vec![1, 2]);
    let ev = run(&mut book, amend(1, None, 5));
    assert_eq!(ev, vec![amended(1, BUY, 100, 5, true)]);
    assert_eq!(queue_ids(&book, BUY, 100), vec![1, 2]);
}

#[test]
fn amend_non_positive_qty_is_rejected_and_book_unchanged() {
    let mut book = book_with(&[limit(1, SELL, 101, 4)]);
    for q in [0, -1, i64::MIN] {
        let ev = run(&mut book, amend(1, None, q));
        assert_eq!(ev, vec![rejected(1, RejectReason::NonPositiveQty)]);
    }
    let ev = run(&mut book, amend(1, Some(0), 2));
    assert_eq!(ev, vec![rejected(1, RejectReason::NonPositivePrice)]);
    assert_eq!(book.order(OrderId(1)).unwrap().qty, Qty(4));
    assert_eq!(book.order(OrderId(1)).unwrap().price, Price(101));
}

#[test]
fn amend_unknown_id_after_fill_and_cancel_is_rejected() {
    let mut book = book_with(&[limit(1, SELL, 101, 2), limit(2, BUY, 101, 2)]);
    // 1 fully filled, 2 never rested.
    for id in [1, 2] {
        assert_eq!(
            run(&mut book, amend(id, None, 1)),
            vec![rejected(id, RejectReason::UnknownId)]
        );
        assert_eq!(
            run(&mut book, cancel(id)),
            vec![rejected(id, RejectReason::UnknownId)]
        );
    }
    assert!(book.is_empty());
}

#[test]
fn amend_partially_filled_order_uses_open_qty() {
    let mut book = book_with(&[
        limit(1, SELL, 101, 10),
        limit(2, SELL, 101, 5),
        limit(3, BUY, 101, 4), // fills 4 of order 1, open = 6
    ]);
    assert_eq!(book.order(OrderId(1)).unwrap().qty, Qty(6));
    // Down to 5 (below open 6): keeps priority.
    let ev = run(&mut book, amend(1, None, 5));
    assert_eq!(
        ev,
        vec![amended(1, SELL, 101, 5, true), delta(SELL, 101, 10)]
    );
    assert_eq!(queue_ids(&book, SELL, 101), vec![1, 2]);
    // Up to 6 (still below the original 10): loses priority.
    let ev = run(&mut book, amend(1, None, 6));
    assert_eq!(
        ev,
        vec![amended(1, SELL, 101, 6, false), delta(SELL, 101, 11)]
    );
    assert_eq!(queue_ids(&book, SELL, 101), vec![2, 1]);
}

#[test]
fn amend_price_change_crosses_and_partially_fills_then_rests() {
    let mut book = book_with(&[
        limit(1, SELL, 101, 2),
        limit(2, SELL, 102, 3),
        limit(3, BUY, 99, 1),
        limit(4, BUY, 99, 10),
        limit(5, BUY, 99, 1),
    ]);
    let ev = run(&mut book, amend(4, Some(102), 8));
    assert_eq!(
        ev,
        vec![
            amended(4, BUY, 102, 8, false),
            delta(BUY, 99, 2),
            trade(1, 4, 101, 2, BUY),
            delta(SELL, 101, 0),
            trade(2, 4, 102, 3, BUY),
            delta(SELL, 102, 0),
            delta(BUY, 102, 3),
        ]
    );
    assert_eq!(queue_ids(&book, BUY, 99), vec![3, 5]);
    assert_eq!(book.order(OrderId(4)).unwrap().qty, Qty(3));
    assert!(book.best_ask().is_none());
}

#[test]
fn amend_price_change_that_fully_fills_leaves_no_order() {
    let mut book = book_with(&[limit(1, SELL, 101, 2), limit(2, BUY, 100, 5)]);
    let ev = run(&mut book, amend(2, Some(101), 2));
    assert_eq!(
        ev,
        vec![
            amended(2, BUY, 101, 2, false),
            delta(BUY, 100, 0),
            trade(1, 2, 101, 2, BUY),
            delta(SELL, 101, 0),
        ]
    );
    assert!(book.is_empty());
    // The id is free again.
    assert_eq!(
        run(&mut book, cancel(2)),
        vec![rejected(2, RejectReason::UnknownId)]
    );
}

#[test]
fn amend_reduce_keeps_priority_then_increase_loses_it() {
    let mut book = book_with(&[
        limit(1, BUY, 100, 5),
        limit(2, BUY, 100, 5),
        limit(3, BUY, 100, 5),
    ]);
    run(&mut book, amend(2, None, 1));
    assert_eq!(queue_ids(&book, BUY, 100), vec![1, 2, 3]);
    run(&mut book, amend(1, None, 9));
    assert_eq!(queue_ids(&book, BUY, 100), vec![2, 3, 1]);
    let ev = run(&mut book, market(9, SELL, 2));
    assert_eq!(
        ev[1..3],
        [trade(2, 9, 100, 1, SELL), trade(3, 9, 100, 1, SELL)]
    );
}

// ------------------------------------------------------------------ market edges

#[test]
fn market_sell_sweeps_bids_high_to_low_and_cancels_rest() {
    let mut book = book_with(&[
        limit(1, BUY, 98, 1),
        limit(2, BUY, 100, 2),
        limit(3, BUY, 99, 3),
    ]);
    let ev = run(&mut book, market(7, SELL, 10));
    assert_eq!(
        ev[1..],
        [
            trade(2, 7, 100, 2, SELL),
            delta(BUY, 100, 0),
            trade(3, 7, 99, 3, SELL),
            delta(BUY, 99, 0),
            trade(1, 7, 98, 1, SELL),
            delta(BUY, 98, 0),
            Event::Cancelled {
                id: OrderId(7),
                remaining: Qty(4),
                reason: CancelReason::NoLiquidity,
            },
        ]
    );
    assert!(book.is_empty());
}

#[test]
fn market_order_on_own_side_only_book_does_not_rest() {
    let mut book = book_with(&[limit(1, BUY, 100, 5)]);
    let ev = run(&mut book, market(2, BUY, 3));
    assert_eq!(ev.len(), 2);
    assert!(book.order(OrderId(2)).is_none());
    assert_eq!(book.order_count(), 1);
}

#[test]
fn limit_at_extreme_prices_matches_correctly() {
    // Highest price the engine accepts; anything above is out of range.
    let max = engine::Limits::default().max_price.0;
    let mut book = book_with(&[limit(1, SELL, max, 1), limit(2, BUY, 1, 1)]);
    assert_eq!(
        run(&mut book, limit(9, BUY, i64::MAX, 1)),
        vec![rejected(9, RejectReason::PriceOutOfRange)]
    );
    let ev = run(&mut book, limit(3, BUY, max, 2));
    assert_eq!(ev[1], trade(1, 3, max, 1, BUY));
    let ev = run(&mut book, limit(4, SELL, 1, 5));
    // Hits bid 3 first (max price), then bid 2 at 1.
    assert_eq!(ev[1], trade(3, 4, max, 1, SELL));
    assert_eq!(ev[3], trade(2, 4, 1, 1, SELL));
}

// ------------------------------------------------------------------ ids

#[test]
fn id_reuse_after_fill_or_cancel_is_a_fresh_order_at_tail() {
    let mut book = book_with(&[
        limit(1, BUY, 100, 1),
        limit(2, BUY, 100, 1),
        cancel(1),
        limit(1, BUY, 100, 1),
    ]);
    assert_eq!(queue_ids(&book, BUY, 100), vec![2, 1]);
    // A taker id equal to a live maker id is rejected, never self-crossed.
    let ev = run(&mut book, market(2, SELL, 1));
    assert_eq!(ev, vec![rejected(2, RejectReason::DuplicateId)]);
}

// ------------------------------------------------------------------ overflow

/// Two orders whose sizes are each valid but whose sum exceeds i64::MAX at one
/// level. The engine must neither panic (debug) nor publish a wrapped negative
/// level total (release). Expected: reject the second order, or saturate safely.
#[test]
fn level_total_overflow_is_handled() {
    let half = i64::MAX / 2 + 1;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut book = book_with(&[limit(1, BUY, 100, half)]);
        let mut out = Vec::new();
        book.process(limit(2, BUY, 100, half), &mut out);
        (book, out)
    }));
    let (book, out) = result.expect("NewOrder input must not panic the engine");
    for e in &out {
        if let Event::BookDelta { qty, .. } = e {
            assert!(qty.0 >= 0, "negative level total published: {e:?}");
        }
    }
    book.check_invariants().expect("invariants hold");
}

#[test]
fn amend_up_overflowing_level_total_is_handled() {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut book = book_with(&[limit(1, SELL, 100, 10), limit(2, SELL, 100, 10)]);
        let mut out = Vec::new();
        book.process(amend(1, None, i64::MAX), &mut out);
        (book, out)
    }));
    let (book, out) = result.expect("Amend input must not panic the engine");
    for e in &out {
        if let Event::BookDelta { qty, .. } = e {
            assert!(qty.0 >= 0, "negative level total published: {e:?}");
        }
    }
    book.check_invariants().expect("invariants hold");
}

// ------------------------------------------------------------------ differential

/// Naive reference book: a flat list of orders with arrival sequence numbers.
#[derive(Clone, Copy)]
struct RefOrder {
    id: u64,
    side: Side,
    price: i64,
    qty: i64,
    seq: u64,
}

#[derive(Default)]
struct RefBook {
    orders: Vec<RefOrder>,
    seq: u64,
}

impl RefBook {
    fn level_total(&self, side: Side, price: i64) -> i64 {
        self.orders
            .iter()
            .filter(|o| o.side == side && o.price == price)
            .map(|o| o.qty)
            .sum()
    }

    fn find(&self, id: u64) -> Option<usize> {
        self.orders.iter().position(|o| o.id == id)
    }

    fn rest(&mut self, id: u64, side: Side, price: i64, qty: i64, out: &mut Vec<Event>) {
        self.seq += 1;
        self.orders.push(RefOrder {
            id,
            side,
            price,
            qty,
            seq: self.seq,
        });
        out.push(delta(side, price, self.level_total(side, price)));
    }

    fn remove(&mut self, idx: usize, out: &mut Vec<Event>) -> RefOrder {
        let o = self.orders.remove(idx);
        out.push(delta(o.side, o.price, self.level_total(o.side, o.price)));
        o
    }

    fn do_match(
        &mut self,
        taker: u64,
        side: Side,
        limit: Option<i64>,
        mut qty: i64,
        out: &mut Vec<Event>,
    ) -> i64 {
        let maker_side = side.opposite();
        while qty > 0 {
            let prices = self
                .orders
                .iter()
                .filter(|o| o.side == maker_side)
                .map(|o| o.price);
            let best = match maker_side {
                Side::Sell => prices.min(),
                Side::Buy => prices.max(),
            };
            let Some(px) = best else { break };
            let ok = match (limit, side) {
                (None, _) => true,
                (Some(l), Side::Buy) => px <= l,
                (Some(l), Side::Sell) => px >= l,
            };
            if !ok {
                break;
            }
            while qty > 0 {
                let Some(idx) = self
                    .orders
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| o.side == maker_side && o.price == px)
                    .min_by_key(|(_, o)| o.seq)
                    .map(|(i, _)| i)
                else {
                    break;
                };
                let fill = qty.min(self.orders[idx].qty);
                self.orders[idx].qty -= fill;
                qty -= fill;
                out.push(trade(self.orders[idx].id, taker, px, fill, side));
                if self.orders[idx].qty == 0 {
                    self.orders.remove(idx);
                }
            }
            out.push(delta(maker_side, px, self.level_total(maker_side, px)));
        }
        qty
    }

    fn process(&mut self, cmd: Command, out: &mut Vec<Event>) {
        match cmd {
            Command::NewOrder {
                id,
                side,
                kind,
                qty,
            } => {
                if self.find(id.0).is_some() {
                    return out.push(rejected(id.0, RejectReason::DuplicateId));
                }
                if qty.0 <= 0 {
                    return out.push(rejected(id.0, RejectReason::NonPositiveQty));
                }
                let limit = match kind {
                    OrderKind::Limit { price } if price.0 <= 0 => {
                        return out.push(rejected(id.0, RejectReason::NonPositivePrice));
                    }
                    OrderKind::Limit { price } => Some(price.0),
                    OrderKind::Market => None,
                };
                out.push(Event::Accepted {
                    id,
                    side,
                    kind,
                    qty,
                });
                let rem = self.do_match(id.0, side, limit, qty.0, out);
                if rem > 0 {
                    match limit {
                        Some(p) => self.rest(id.0, side, p, rem, out),
                        None => out.push(Event::Cancelled {
                            id,
                            remaining: Qty(rem),
                            reason: CancelReason::NoLiquidity,
                        }),
                    }
                }
            }
            Command::Cancel { id } => match self.find(id.0) {
                Some(idx) => {
                    let o = self.remove(idx, out);
                    out.push(Event::Cancelled {
                        id,
                        remaining: Qty(o.qty),
                        reason: CancelReason::UserRequested,
                    });
                }
                None => out.push(rejected(id.0, RejectReason::UnknownId)),
            },
            Command::Amend {
                id,
                new_price,
                new_qty,
            } => {
                let Some(idx) = self.find(id.0) else {
                    return out.push(rejected(id.0, RejectReason::UnknownId));
                };
                if new_qty.0 <= 0 {
                    return out.push(rejected(id.0, RejectReason::NonPositiveQty));
                }
                if new_price.is_some_and(|p| p.0 <= 0) {
                    return out.push(rejected(id.0, RejectReason::NonPositivePrice));
                }
                let o = self.orders[idx];
                let px = new_price.map_or(o.price, |p| p.0);
                if px == o.price {
                    let kept = new_qty.0 <= o.qty;
                    self.orders[idx].qty = new_qty.0;
                    if !kept {
                        self.seq += 1;
                        self.orders[idx].seq = self.seq;
                    }
                    out.push(amended(id.0, o.side, px, new_qty.0, kept));
                    if new_qty.0 != o.qty {
                        out.push(delta(o.side, px, self.level_total(o.side, px)));
                    }
                } else {
                    out.push(amended(id.0, o.side, px, new_qty.0, false));
                    self.remove(idx, out);
                    let rem = self.do_match(id.0, o.side, Some(px), new_qty.0, out);
                    if rem > 0 {
                        self.rest(id.0, o.side, px, rem, out);
                    }
                }
            }
        }
    }
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % ((hi - lo + 1) as u64)) as i64
    }
}

fn random_command(rng: &mut Lcg) -> Command {
    let id = rng.range(1, 40) as u64;
    let side = if rng.next().is_multiple_of(2) {
        BUY
    } else {
        SELL
    };
    match rng.range(0, 9) {
        0..=4 => limit(id, side, rng.range(95, 105), rng.range(-1, 12)),
        5 => market(id, side, rng.range(0, 25)),
        6 => cancel(id),
        _ => {
            let p = match rng.range(0, 3) {
                0 => None,
                _ => Some(rng.range(-1, 106)),
            };
            amend(id, p, rng.range(-1, 15))
        }
    }
}

#[test]
fn differential_against_reference_model() {
    for seed in 0..300u64 {
        let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut book = OrderBook::new();
        let mut reference = RefBook::default();
        for step in 0..400 {
            let cmd = random_command(&mut rng);
            let mut got = Vec::new();
            let mut want = Vec::new();
            book.process(cmd, &mut got);
            reference.process(cmd, &mut want);
            assert_eq!(got, want, "seed {seed} step {step} cmd {cmd:?}");
            book.check_invariants().expect("invariants hold");
            assert_eq!(book.order_count(), reference.orders.len());
        }
        // Final queue order per level matches time priority in the model.
        for side in [BUY, SELL] {
            for px in 95..=105 {
                let mut want: Vec<_> = reference
                    .orders
                    .iter()
                    .filter(|o| o.side == side && o.price == px)
                    .collect();
                want.sort_by_key(|o| o.seq);
                let want: Vec<u64> = want.iter().map(|o| o.id).collect();
                assert_eq!(queue_ids(&book, side, px), want, "seed {seed}");
            }
        }
    }
}

/// No positive-size `BookDelta` may refer to a level that does not exist after
/// the command, and every touched level's final delta must match the book.
#[test]
fn last_delta_per_level_matches_book_state() {
    for seed in 0..200u64 {
        let mut rng = Lcg(seed ^ 0xDEAD_BEEF);
        let mut book = OrderBook::new();
        for _ in 0..300 {
            let cmd = random_command(&mut rng);
            let mut out = Vec::new();
            book.process(cmd, &mut out);
            let mut last = std::collections::BTreeMap::new();
            for e in &out {
                if let Event::BookDelta { side, price, qty } = e {
                    last.insert((*side == BUY, price.0), qty.0);
                }
            }
            for ((is_buy, px), qty) in last {
                let side = if is_buy { BUY } else { SELL };
                let actual: i64 = book.queue(side, Price(px)).iter().map(|o| o.qty.0).sum();
                assert_eq!(qty, actual, "seed {seed} cmd {cmd:?}");
            }
        }
    }
}

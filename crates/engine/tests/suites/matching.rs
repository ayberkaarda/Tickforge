// Shared test body, included once per book implementation by `tests/matching.rs`;
// `OrderBook` is the book under test.

use engine::{AccountId, StpMode, 
    CancelReason, Command, Event, LevelView, Limits, OrderId, OrderKind, Price, Qty,
    RejectReason, Side,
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
        account: AccountId(0),
        stp: StpMode::None,
    }
}

fn market(id: u64, side: Side, qty: i64) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Market,
        qty: Qty(qty),
        account: AccountId(0),
        stp: StpMode::None,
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

fn accepted_limit(id: u64, side: Side, price: i64, qty: i64) -> Event {
    Event::Accepted {
        id: OrderId(id),
        side,
        kind: OrderKind::Limit {
            price: Price(price),
        },
        qty: Qty(qty),
    }
}

fn accepted_market(id: u64, side: Side, qty: i64) -> Event {
    Event::Accepted {
        id: OrderId(id),
        side,
        kind: OrderKind::Market,
        qty: Qty(qty),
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

/// Run one command and return only the events it produced.
fn run(book: &mut OrderBook, cmd: Command) -> Vec<Event> {
    let mut out = Vec::new();
    book.process(cmd, &mut out);
    book.check_invariants().expect("invariants hold");
    out
}

/// Build a book from setup commands, discarding their events.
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

fn level(price: i64, qty: i64, orders: usize) -> LevelView {
    LevelView {
        price: Price(price),
        qty: Qty(qty),
        orders,
    }
}

#[test]
fn limit_orders_rest_without_crossing() {
    let mut book = OrderBook::new();
    assert_eq!(
        run(&mut book, limit(1, BUY, 99, 5)),
        vec![accepted_limit(1, BUY, 99, 5), delta(BUY, 99, 5)]
    );
    assert_eq!(
        run(&mut book, limit(2, SELL, 101, 3)),
        vec![accepted_limit(2, SELL, 101, 3), delta(SELL, 101, 3)]
    );
    assert_eq!(book.best_bid(), Some(level(99, 5, 1)));
    assert_eq!(book.best_ask(), Some(level(101, 3, 1)));
    assert_eq!(book.order_count(), 2);
}

#[test]
fn exact_cross_fills_both_and_clears_level() {
    let mut book = book_with(&[limit(1, SELL, 100, 5)]);
    assert_eq!(
        run(&mut book, limit(2, BUY, 100, 5)),
        vec![
            accepted_limit(2, BUY, 100, 5),
            trade(1, 2, 100, 5, BUY),
            delta(SELL, 100, 0),
        ]
    );
    assert!(book.is_empty());
    assert_eq!(book.best_ask(), None);
    assert_eq!(book.best_bid(), None);
}

#[test]
fn taker_smaller_than_maker_partially_fills_maker() {
    let mut book = book_with(&[limit(1, SELL, 100, 10)]);
    assert_eq!(
        run(&mut book, limit(2, BUY, 100, 4)),
        vec![
            accepted_limit(2, BUY, 100, 4),
            trade(1, 2, 100, 4, BUY),
            delta(SELL, 100, 6),
        ]
    );
    assert_eq!(book.order(OrderId(1)).map(|o| o.qty), Some(Qty(6)));
    assert_eq!(book.best_bid(), None);
}

#[test]
fn taker_larger_than_maker_rests_remainder() {
    let mut book = book_with(&[limit(1, SELL, 100, 3)]);
    assert_eq!(
        run(&mut book, limit(2, BUY, 101, 10)),
        vec![
            accepted_limit(2, BUY, 101, 10),
            trade(1, 2, 100, 3, BUY),
            delta(SELL, 100, 0),
            delta(BUY, 101, 7),
        ]
    );
    assert_eq!(book.best_bid(), Some(level(101, 7, 1)));
    assert_eq!(book.best_ask(), None);
}

#[test]
fn aggressive_order_sweeps_multiple_levels_at_maker_prices() {
    let mut book = book_with(&[
        limit(1, SELL, 100, 2),
        limit(2, SELL, 101, 3),
        limit(3, SELL, 102, 4),
        limit(4, SELL, 103, 1),
    ]);
    assert_eq!(
        run(&mut book, limit(5, BUY, 102, 7)),
        vec![
            accepted_limit(5, BUY, 102, 7),
            trade(1, 5, 100, 2, BUY),
            delta(SELL, 100, 0),
            trade(2, 5, 101, 3, BUY),
            delta(SELL, 101, 0),
            trade(3, 5, 102, 2, BUY),
            delta(SELL, 102, 2),
        ]
    );
    let depth = book.depth(10);
    assert!(depth.bids.is_empty());
    assert_eq!(depth.asks, vec![level(102, 2, 1), level(103, 1, 1)]);
}

#[test]
fn sell_side_sweep_walks_bids_from_highest() {
    let mut book = book_with(&[limit(1, BUY, 99, 2), limit(2, BUY, 100, 2)]);
    assert_eq!(
        run(&mut book, limit(3, SELL, 99, 5)),
        vec![
            accepted_limit(3, SELL, 99, 5),
            trade(2, 3, 100, 2, SELL),
            delta(BUY, 100, 0),
            trade(1, 3, 99, 2, SELL),
            delta(BUY, 99, 0),
            delta(SELL, 99, 1),
        ]
    );
}

#[test]
fn orders_at_same_price_fill_in_arrival_order() {
    let mut book = book_with(&[
        limit(1, SELL, 100, 2),
        limit(2, SELL, 100, 2),
        limit(3, SELL, 100, 2),
    ]);
    assert_eq!(
        run(&mut book, limit(4, BUY, 100, 3)),
        vec![
            accepted_limit(4, BUY, 100, 3),
            trade(1, 4, 100, 2, BUY),
            trade(2, 4, 100, 1, BUY),
            delta(SELL, 100, 3),
        ]
    );
    assert_eq!(queue_ids(&book, SELL, 100), vec![2, 3]);
}

#[test]
fn cancel_in_middle_of_queue_keeps_neighbours_order() {
    let mut book = book_with(&[
        limit(1, BUY, 100, 1),
        limit(2, BUY, 100, 2),
        limit(3, BUY, 100, 3),
    ]);
    assert_eq!(
        run(&mut book, cancel(2)),
        vec![
            delta(BUY, 100, 4),
            Event::Cancelled {
                id: OrderId(2),
                remaining: Qty(2),
                reason: CancelReason::UserRequested,
            },
        ]
    );
    assert_eq!(queue_ids(&book, BUY, 100), vec![1, 3]);
    assert_eq!(book.order(OrderId(2)), None);
}

#[test]
fn cancel_last_order_removes_level() {
    let mut book = book_with(&[limit(1, SELL, 105, 4)]);
    assert_eq!(
        run(&mut book, cancel(1)),
        vec![
            delta(SELL, 105, 0),
            Event::Cancelled {
                id: OrderId(1),
                remaining: Qty(4),
                reason: CancelReason::UserRequested,
            },
        ]
    );
    assert!(book.is_empty());
}

#[test]
fn cancel_unknown_id_is_rejected() {
    let mut book = book_with(&[limit(1, BUY, 100, 1)]);
    assert_eq!(
        run(&mut book, cancel(42)),
        vec![rejected(42, RejectReason::UnknownId)]
    );
    assert_eq!(book.order_count(), 1);
}

#[test]
fn duplicate_live_id_is_rejected() {
    let mut book = book_with(&[limit(1, BUY, 100, 1)]);
    assert_eq!(
        run(&mut book, limit(1, SELL, 101, 1)),
        vec![rejected(1, RejectReason::DuplicateId)]
    );
    assert_eq!(book.best_ask(), None);
}

#[test]
fn non_positive_qty_and_price_are_rejected() {
    let mut book = OrderBook::new();
    assert_eq!(
        run(&mut book, limit(1, BUY, 100, 0)),
        vec![rejected(1, RejectReason::NonPositiveQty)]
    );
    assert_eq!(
        run(&mut book, limit(2, BUY, 0, 5)),
        vec![rejected(2, RejectReason::NonPositivePrice)]
    );
    assert_eq!(
        run(&mut book, market(3, SELL, -1)),
        vec![rejected(3, RejectReason::NonPositiveQty)]
    );
    assert!(book.is_empty());
}

#[test]
fn market_order_on_empty_book_is_cancelled() {
    let mut book = OrderBook::new();
    assert_eq!(
        run(&mut book, market(1, BUY, 5)),
        vec![
            accepted_market(1, BUY, 5),
            Event::Cancelled {
                id: OrderId(1),
                remaining: Qty(5),
                reason: CancelReason::NoLiquidity,
            },
        ]
    );
    assert!(book.is_empty());
}

#[test]
fn market_order_with_partial_liquidity_cancels_remainder() {
    let mut book = book_with(&[limit(1, BUY, 100, 2), limit(2, BUY, 90, 1)]);
    assert_eq!(
        run(&mut book, market(3, SELL, 5)),
        vec![
            accepted_market(3, SELL, 5),
            trade(1, 3, 100, 2, SELL),
            delta(BUY, 100, 0),
            trade(2, 3, 90, 1, SELL),
            delta(BUY, 90, 0),
            Event::Cancelled {
                id: OrderId(3),
                remaining: Qty(2),
                reason: CancelReason::NoLiquidity,
            },
        ]
    );
    assert!(book.is_empty());
}

#[test]
fn market_order_fully_filled_never_rests() {
    let mut book = book_with(&[limit(1, SELL, 100, 5)]);
    assert_eq!(
        run(&mut book, market(2, BUY, 5)),
        vec![
            accepted_market(2, BUY, 5),
            trade(1, 2, 100, 5, BUY),
            delta(SELL, 100, 0),
        ]
    );
    assert!(book.is_empty());
}

#[test]
fn amend_down_keeps_queue_priority() {
    let mut book = book_with(&[limit(1, SELL, 100, 5), limit(2, SELL, 100, 5)]);
    assert_eq!(
        run(&mut book, amend(1, None, 2)),
        vec![amended(1, SELL, 100, 2, true), delta(SELL, 100, 7)]
    );
    assert_eq!(queue_ids(&book, SELL, 100), vec![1, 2]);
    assert_eq!(
        run(&mut book, limit(3, BUY, 100, 2)),
        vec![
            accepted_limit(3, BUY, 100, 2),
            trade(1, 3, 100, 2, BUY),
            delta(SELL, 100, 5),
        ]
    );
}

#[test]
fn amend_up_loses_queue_priority() {
    let mut book = book_with(&[limit(1, SELL, 100, 5), limit(2, SELL, 100, 5)]);
    assert_eq!(
        run(&mut book, amend(1, Some(100), 8)),
        vec![amended(1, SELL, 100, 8, false), delta(SELL, 100, 13)]
    );
    assert_eq!(queue_ids(&book, SELL, 100), vec![2, 1]);
    assert_eq!(
        run(&mut book, limit(3, BUY, 100, 1)),
        vec![
            accepted_limit(3, BUY, 100, 1),
            trade(2, 3, 100, 1, BUY),
            delta(SELL, 100, 12),
        ]
    );
}

#[test]
fn amend_to_new_non_crossing_price_requeues_at_tail() {
    let mut book = book_with(&[
        limit(1, BUY, 99, 3),
        limit(2, BUY, 100, 4),
        limit(3, SELL, 105, 1),
    ]);
    assert_eq!(
        run(&mut book, amend(2, Some(99), 4)),
        vec![
            amended(2, BUY, 99, 4, false),
            delta(BUY, 100, 0),
            delta(BUY, 99, 7),
        ]
    );
    assert_eq!(queue_ids(&book, BUY, 99), vec![1, 2]);
    assert_eq!(book.depth(5).bids, vec![level(99, 7, 2)]);
}

#[test]
fn amend_price_crossing_book_matches_as_aggressor() {
    let mut book = book_with(&[
        limit(1, BUY, 98, 6),
        limit(2, SELL, 100, 2),
        limit(3, SELL, 101, 2),
    ]);
    assert_eq!(
        run(&mut book, amend(1, Some(100), 5)),
        vec![
            amended(1, BUY, 100, 5, false),
            delta(BUY, 98, 0),
            trade(2, 1, 100, 2, BUY),
            delta(SELL, 100, 0),
            delta(BUY, 100, 3),
        ]
    );
    assert_eq!(book.best_bid(), Some(level(100, 3, 1)));
    assert_eq!(book.best_ask(), Some(level(101, 2, 1)));
}

#[test]
fn amend_unknown_or_invalid_is_rejected_without_change() {
    let mut book = book_with(&[limit(1, BUY, 100, 5)]);
    assert_eq!(
        run(&mut book, amend(9, None, 1)),
        vec![rejected(9, RejectReason::UnknownId)]
    );
    assert_eq!(
        run(&mut book, amend(1, None, 0)),
        vec![rejected(1, RejectReason::NonPositiveQty)]
    );
    assert_eq!(
        run(&mut book, amend(1, Some(-3), 2)),
        vec![rejected(1, RejectReason::NonPositivePrice)]
    );
    assert_eq!(book.best_bid(), Some(level(100, 5, 1)));
}

#[test]
fn depth_snapshot_lists_best_levels_first_and_truncates() {
    let book = book_with(&[
        limit(1, BUY, 97, 1),
        limit(2, BUY, 99, 2),
        limit(3, BUY, 98, 3),
        limit(4, BUY, 99, 4),
        limit(5, SELL, 103, 5),
        limit(6, SELL, 101, 6),
    ]);
    let depth = book.depth(2);
    assert_eq!(depth.bids, vec![level(99, 6, 2), level(98, 3, 1)]);
    assert_eq!(depth.asks, vec![level(101, 6, 1), level(103, 5, 1)]);
}

#[test]
fn same_commands_produce_identical_events() {
    let cmds = [
        limit(1, BUY, 100, 5),
        limit(2, BUY, 101, 3),
        limit(3, SELL, 103, 4),
        limit(4, SELL, 102, 2),
        amend(1, None, 2),
        limit(5, SELL, 100, 6),
        market(6, BUY, 10),
        cancel(1),
        limit(7, BUY, 99, 1),
        amend(7, Some(104), 1),
    ];
    let replay = || {
        let mut book = OrderBook::new();
        let mut out = Vec::new();
        for &cmd in &cmds {
            book.process(cmd, &mut out);
        }
        (out, book.depth(usize::MAX))
    };
    assert_eq!(replay(), replay());
}

#[test]
fn commands_and_events_round_trip_through_json() {
    let cmd = limit(1, BUY, 100, 5);
    let json = serde_json::to_string(&cmd).unwrap();
    assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), cmd);

    let mut book = book_with(&[limit(2, SELL, 100, 5)]);
    for event in run(&mut book, cmd) {
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
    }
}

#[test]
fn amended_up_order_fills_after_later_arrivals_at_its_level() {
    let mut book = book_with(&[
        limit(1, BUY, 100, 2),
        limit(2, BUY, 100, 2),
        limit(3, BUY, 100, 2),
    ]);
    // Grow the middle order, then shrink it back: the lost priority stays lost.
    run(&mut book, amend(2, None, 4));
    assert_eq!(
        run(&mut book, amend(2, None, 2)),
        vec![amended(2, BUY, 100, 2, true), delta(BUY, 100, 6)]
    );
    assert_eq!(
        run(&mut book, market(4, SELL, 6)),
        vec![
            accepted_market(4, SELL, 6),
            trade(1, 4, 100, 2, SELL),
            trade(3, 4, 100, 2, SELL),
            trade(2, 4, 100, 2, SELL),
            delta(BUY, 100, 0),
        ]
    );
}

#[test]
fn orders_beyond_configured_limits_are_rejected() {
    let max = Limits::default();
    let mut book = OrderBook::new();
    assert_eq!(book.limits(), max);
    assert_eq!(
        run(&mut book, limit(1, BUY, 100, max.max_qty.0 + 1)),
        vec![rejected(1, RejectReason::QtyTooLarge)]
    );
    assert_eq!(
        run(&mut book, market(2, SELL, i64::MAX)),
        vec![rejected(2, RejectReason::QtyTooLarge)]
    );
    assert_eq!(
        run(&mut book, limit(3, SELL, max.max_price.0 + 1, 1)),
        vec![rejected(3, RejectReason::PriceOutOfRange)]
    );
    run(&mut book, limit(4, BUY, 100, max.max_qty.0));
    assert_eq!(
        run(&mut book, amend(4, None, max.max_qty.0 + 1)),
        vec![rejected(4, RejectReason::QtyTooLarge)]
    );
    assert_eq!(
        run(&mut book, amend(4, Some(i64::MAX), 1)),
        vec![rejected(4, RejectReason::PriceOutOfRange)]
    );
    assert_eq!(book.best_bid(), Some(level(100, max.max_qty.0, 1)));
}

#[test]
fn level_total_overflow_is_rejected_even_with_permissive_limits() {
    let mut book = OrderBook::with_limits(Limits {
        max_qty: Qty(i64::MAX),
        max_price: Price(i64::MAX),
    });
    let half = i64::MAX / 2 + 1;
    run(&mut book, limit(1, SELL, 100, half));
    assert_eq!(
        run(&mut book, limit(2, SELL, 100, half)),
        vec![rejected(2, RejectReason::QtyTooLarge)]
    );
    run(&mut book, limit(3, SELL, 100, 10));
    assert_eq!(
        run(&mut book, amend(3, None, i64::MAX)),
        vec![rejected(3, RejectReason::QtyTooLarge)]
    );
    // Moving an order onto a nearly full level is refused as well.
    run(&mut book, limit(4, SELL, 101, half));
    assert_eq!(
        run(&mut book, amend(4, Some(100), half)),
        vec![rejected(4, RejectReason::QtyTooLarge)]
    );
    // Shrinking the head and growing within headroom still works.
    assert_eq!(
        run(&mut book, amend(1, None, half - 10)),
        vec![
            amended(1, SELL, 100, half - 10, true),
            delta(SELL, 100, half)
        ]
    );
    assert_eq!(book.best_ask(), Some(level(100, half, 2)));
}

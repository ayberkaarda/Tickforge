//! Self-trade prevention rules (ADR 0004), pinned event for event.
//!
//! Every case runs against the naive reference engine, `BaselineBook`,
//! `DenseBook` and a `DenseBook` with a 64-tick window. The property tests
//! (`property.rs`) cover random streams with accounts from a small set; these
//! cases fix the exact event order the rules promise:
//!
//! - the aggressor's mode decides; the resting order's mode only matters when
//!   that order is itself amended across the book;
//! - a cancelled maker's `Cancelled { reason: SelfTrade }` sits where its trade
//!   would have been, before the level's `BookDelta`;
//! - a stopped aggressor's `Cancelled { reason: SelfTrade }` comes last, after
//!   the `BookDelta` of the level it stopped at (none if that level did not
//!   change), and its remainder never rests.

mod reference;

use engine::{
    AccountId, BaselineBook, Book, CancelReason, Command, DenseBook, DenseConfig, Event, Limits,
    OrderId, OrderKind, Price, Qty, Side, StpMode,
};
use reference::ReferenceBook;

use Side::{Buy, Sell};
use StpMode::{CancelBoth, CancelNewest, CancelOldest};

fn limit_as(id: u64, side: Side, price: i64, qty: i64, account: u32, stp: StpMode) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Limit {
            price: Price(price),
        },
        qty: Qty(qty),
        account: AccountId(account),
        stp,
    }
}

/// A resting order for `account`; its own mode is `None` unless a case needs one.
fn rest(id: u64, side: Side, price: i64, qty: i64, account: u32) -> Command {
    limit_as(id, side, price, qty, account, StpMode::None)
}

fn market_as(id: u64, side: Side, qty: i64, account: u32, stp: StpMode) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Market,
        qty: Qty(qty),
        account: AccountId(account),
        stp,
    }
}

fn amend(id: u64, price: i64, qty: i64) -> Command {
    Command::Amend {
        id: OrderId(id),
        new_price: Some(Price(price)),
        new_qty: Qty(qty),
    }
}

fn accepted(cmd: Command) -> Event {
    let Command::NewOrder {
        id,
        side,
        kind,
        qty,
        ..
    } = cmd
    else {
        unreachable!("only new orders are accepted")
    };
    Event::Accepted {
        id,
        side,
        kind,
        qty,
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

fn stp_cancel(id: u64, remaining: i64) -> Event {
    Event::Cancelled {
        id: OrderId(id),
        remaining: Qty(remaining),
        reason: CancelReason::SelfTrade,
    }
}

fn delta(side: Side, price: i64, qty: i64) -> Event {
    Event::BookDelta {
        side,
        price: Price(price),
        qty: Qty(qty),
    }
}

fn run(book: &mut dyn Book, cmd: Command) -> Vec<Event> {
    let mut out = Vec::new();
    book.process(cmd, &mut out);
    book.check_invariants().expect("invariants hold");
    out
}

fn setup(book: &mut dyn Book, cmds: &[Command]) {
    for &cmd in cmds {
        let events = run(book, cmd);
        assert!(
            !events.iter().any(|e| matches!(e, Event::Trade { .. })),
            "setup must not trade: {cmd:?}"
        );
    }
}

fn queue_ids(book: &dyn Book, side: Side, price: i64) -> Vec<u64> {
    book.queue(side, Price(price))
        .iter()
        .map(|o| o.id.0)
        .collect()
}

/// Asks used by several cases: two levels with accounts mixed in the queues,
/// and a third level behind them.
///
/// ```text
/// 100: #1 acct 1 x2, #2 acct 2 x3, #3 acct 1 x4
/// 101: #4 acct 1 x5, #5 acct 3 x6
/// 102: #6 acct 2 x1
/// ```
fn mixed_asks(book: &mut dyn Book) {
    setup(
        book,
        &[
            rest(1, Sell, 100, 2, 1),
            rest(2, Sell, 100, 3, 2),
            rest(3, Sell, 100, 4, 1),
            rest(4, Sell, 101, 5, 1),
            rest(5, Sell, 101, 6, 3),
            rest(6, Sell, 102, 1, 2),
        ],
    );
}

// ------------------------------------------------------------------ cases

/// `None` (the default) trades with the same account like with any other.
fn none_trades_with_own_orders(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    setup(&mut *book, &[limit_as(1, Sell, 100, 5, 7, CancelBoth)]);
    let buy = limit_as(2, Buy, 100, 5, 7, StpMode::None);
    assert_eq!(
        run(&mut *book, buy),
        vec![accepted(buy), trade(1, 2, 100, 5, Buy), delta(Sell, 100, 0)],
        "the maker's own mode never applies to it as a maker"
    );
    assert!(book.is_empty());
}

/// Different accounts trade normally whatever the aggressor's mode.
fn other_accounts_trade_normally(make: fn() -> Box<dyn Book>) {
    for mode in [CancelNewest, CancelOldest, CancelBoth] {
        let mut book = make();
        setup(&mut *book, &[rest(1, Sell, 100, 5, 1)]);
        let buy = limit_as(2, Buy, 100, 3, 2, mode);
        assert_eq!(
            run(&mut *book, buy),
            vec![accepted(buy), trade(1, 2, 100, 3, Buy), delta(Sell, 100, 2)],
            "{mode:?}"
        );
    }
}

/// `CancelNewest` trades down to the first own maker, then cancels the rest of
/// the aggressor. The own maker and everything behind it stay untouched.
fn cancel_newest_stops_at_first_own_maker(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    mixed_asks(&mut *book);
    // Account 2 trades #1 (acct 1) and stops at its own #2.
    let buy = limit_as(10, Buy, 102, 10, 2, CancelNewest);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            trade(1, 10, 100, 2, Buy),
            delta(Sell, 100, 7),
            stp_cancel(10, 8),
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 100), [2, 3]);
    assert_eq!(queue_ids(&*book, Sell, 101), [4, 5]);
    assert_eq!(book.order(OrderId(10)), None, "the remainder never rests");
    assert_eq!(book.best_bid(), None);
}

/// Stopping at a level's first order leaves that level unchanged: no
/// `BookDelta` for it, even after earlier levels traded.
fn cancel_newest_emits_no_delta_for_an_untouched_level(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    mixed_asks(&mut *book);
    // Account 1 owns the head of 100: nothing at all happens to the book.
    let buy = limit_as(10, Buy, 102, 10, 1, CancelNewest);
    assert_eq!(
        run(&mut *book, buy),
        vec![accepted(buy), stp_cancel(10, 10)]
    );
    assert_eq!(queue_ids(&*book, Sell, 100), [1, 2, 3]);

    // Account 3 sweeps 100 entirely and trades acct 1's #4 at 101, then its
    // own #5 stops it. 101 changed, so it does get a delta.
    let buy = limit_as(11, Buy, 102, 20, 3, CancelNewest);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            trade(1, 11, 100, 2, Buy),
            trade(2, 11, 100, 3, Buy),
            trade(3, 11, 100, 4, Buy),
            delta(Sell, 100, 0),
            trade(4, 11, 101, 5, Buy),
            delta(Sell, 101, 6),
            stp_cancel(11, 6),
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 101), [5]);
}

/// `CancelOldest` cancels every own maker it meets, in queue order and in
/// place of the trade, and keeps matching through several levels.
fn cancel_oldest_sweeps_through_own_makers(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    mixed_asks(&mut *book);
    let buy = limit_as(10, Buy, 102, 8, 1, CancelOldest);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            stp_cancel(1, 2),
            trade(2, 10, 100, 3, Buy),
            stp_cancel(3, 4),
            delta(Sell, 100, 0),
            stp_cancel(4, 5),
            trade(5, 10, 101, 5, Buy),
            delta(Sell, 101, 1),
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 101), [5]);
    assert_eq!(queue_ids(&*book, Sell, 102), [6]);
    assert_eq!(book.order_count(), 2);
}

/// Under `CancelOldest` a limit remainder still rests; a market remainder is
/// still `NoLiquidity`.
fn cancel_oldest_remainder_rests_or_runs_out(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    mixed_asks(&mut *book);
    let buy = limit_as(10, Buy, 101, 20, 1, CancelOldest);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            stp_cancel(1, 2),
            trade(2, 10, 100, 3, Buy),
            stp_cancel(3, 4),
            delta(Sell, 100, 0),
            stp_cancel(4, 5),
            trade(5, 10, 101, 6, Buy),
            delta(Sell, 101, 0),
            delta(Buy, 101, 11),
        ]
    );
    assert_eq!(book.order(OrderId(10)).map(|o| o.qty), Some(Qty(11)));

    let mut book = make();
    setup(
        &mut *book,
        &[rest(1, Buy, 99, 4, 5), rest(2, Buy, 98, 6, 6)],
    );
    let sell = market_as(10, Sell, 20, 5, CancelOldest);
    assert_eq!(
        run(&mut *book, sell),
        vec![
            accepted(sell),
            stp_cancel(1, 4),
            delta(Buy, 99, 0),
            trade(2, 10, 98, 6, Sell),
            delta(Buy, 98, 0),
            Event::Cancelled {
                id: OrderId(10),
                remaining: Qty(14),
                reason: CancelReason::NoLiquidity,
            },
        ]
    );
    assert!(book.is_empty());
}

/// `CancelBoth` cancels the own maker, publishes the level, then cancels the
/// aggressor's remainder.
fn cancel_both_cancels_maker_then_aggressor(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    mixed_asks(&mut *book);
    // Account 2 trades #1, cancels its own #2, stops; #3 stays at the head.
    let buy = limit_as(10, Buy, 102, 10, 2, CancelBoth);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            trade(1, 10, 100, 2, Buy),
            stp_cancel(2, 3),
            delta(Sell, 100, 4),
            stp_cancel(10, 8),
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 100), [3]);
    assert_eq!(book.best_bid(), None);

    // A level emptied by the cancelled maker alone reports 0.
    let mut book = make();
    setup(
        &mut *book,
        &[rest(1, Sell, 100, 2, 4), rest(2, Sell, 101, 3, 5)],
    );
    let buy = limit_as(10, Buy, 101, 5, 4, CancelBoth);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            stp_cancel(1, 2),
            delta(Sell, 100, 0),
            stp_cancel(10, 5),
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 101), [2]);
}

/// A market aggressor stopped by prevention is cancelled as `SelfTrade`, not
/// `NoLiquidity`.
fn market_aggressor_stopped_reports_self_trade(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    setup(
        &mut *book,
        &[rest(1, Buy, 99, 4, 2), rest(2, Buy, 99, 4, 1)],
    );
    let sell = market_as(10, Sell, 50, 1, CancelNewest);
    assert_eq!(
        run(&mut *book, sell),
        vec![
            accepted(sell),
            trade(1, 10, 99, 4, Sell),
            delta(Buy, 99, 4),
            stp_cancel(10, 46),
        ]
    );
}

/// An amend that crosses makes the amended order the aggressor, under its own
/// account and the mode it was entered with.
fn amend_into_own_orders_uses_the_orders_mode(make: fn() -> Box<dyn Book>) {
    // CancelNewest: the amended order trades #2, then stops at its own #3 and
    // is gone; #3 keeps resting.
    let mut book = make();
    setup(
        &mut *book,
        &[
            limit_as(1, Buy, 99, 5, 1, CancelNewest),
            rest(2, Sell, 100, 2, 2),
            rest(3, Sell, 100, 3, 1),
        ],
    );
    assert_eq!(
        run(&mut *book, amend(1, 100, 5)),
        vec![
            Event::Amended {
                id: OrderId(1),
                side: Buy,
                price: Price(100),
                qty: Qty(5),
                priority_kept: false,
            },
            delta(Buy, 99, 0),
            trade(2, 1, 100, 2, Buy),
            delta(Sell, 100, 3),
            stp_cancel(1, 3),
        ]
    );
    assert_eq!(book.order(OrderId(1)), None);
    assert_eq!(queue_ids(&*book, Sell, 100), [3]);

    // CancelOldest: the amended order cancels its own #3 at 100, trades #2 at
    // 101 and rests the remainder at its new price.
    let mut book = make();
    setup(
        &mut *book,
        &[
            limit_as(1, Buy, 99, 5, 1, CancelOldest),
            rest(3, Sell, 100, 3, 1),
            rest(2, Sell, 101, 2, 2),
        ],
    );
    assert_eq!(
        run(&mut *book, amend(1, 101, 4)),
        vec![
            Event::Amended {
                id: OrderId(1),
                side: Buy,
                price: Price(101),
                qty: Qty(4),
                priority_kept: false,
            },
            delta(Buy, 99, 0),
            stp_cancel(3, 3),
            delta(Sell, 100, 0),
            trade(2, 1, 101, 2, Buy),
            delta(Sell, 101, 0),
            delta(Buy, 101, 2),
        ]
    );
    assert_eq!(book.order(OrderId(1)).map(|o| o.qty), Some(Qty(2)));

    // A re-rested order keeps its account and mode: amending it across again
    // still prevents the self-trade (here: CancelBoth).
    let mut book = make();
    setup(
        &mut *book,
        &[
            limit_as(1, Sell, 105, 5, 9, CancelBoth),
            rest(2, Buy, 100, 1, 9),
        ],
    );
    let moved = run(&mut *book, amend(1, 104, 6));
    assert_eq!(moved.len(), 3, "a passive move: Amended, two deltas");
    assert_eq!(
        run(&mut *book, amend(1, 100, 6)),
        vec![
            Event::Amended {
                id: OrderId(1),
                side: Sell,
                price: Price(100),
                qty: Qty(6),
                priority_kept: false,
            },
            delta(Sell, 104, 0),
            stp_cancel(2, 1),
            delta(Buy, 100, 0),
            stp_cancel(1, 6),
        ]
    );
    assert!(book.is_empty());
}

/// Ids of orders removed by prevention are free again, like any cancelled id.
fn self_trade_cancels_free_their_ids(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    setup(&mut *book, &[rest(1, Sell, 100, 2, 1)]);
    let buy = limit_as(2, Buy, 100, 2, 1, CancelBoth);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            stp_cancel(1, 2),
            delta(Sell, 100, 0),
            stp_cancel(2, 2),
        ]
    );
    for id in [1, 2] {
        let again = rest(id, Buy, 90, 1, 1);
        assert_eq!(
            run(&mut *book, again),
            vec![accepted(again), delta(Buy, 90, id as i64)]
        );
    }
}

/// An aggressor filled exactly by the maker in front of an own order never
/// reaches it: no prevention event.
fn filled_aggressor_never_reaches_own_order(make: fn() -> Box<dyn Book>) {
    let mut book = make();
    setup(
        &mut *book,
        &[rest(1, Sell, 100, 3, 2), rest(2, Sell, 100, 3, 1)],
    );
    let buy = limit_as(10, Buy, 100, 3, 1, CancelBoth);
    assert_eq!(
        run(&mut *book, buy),
        vec![
            accepted(buy),
            trade(1, 10, 100, 3, Buy),
            delta(Sell, 100, 3)
        ]
    );
    assert_eq!(queue_ids(&*book, Sell, 100), [2]);
}

// ------------------------------------------------------------------ books

fn reference_book() -> Box<dyn Book> {
    Box::new(ReferenceBook::with_limits(Limits::default()))
}

fn baseline() -> Box<dyn Book> {
    Box::new(BaselineBook::new())
}

fn dense() -> Box<dyn Book> {
    Box::new(DenseBook::new())
}

fn dense_small_window() -> Box<dyn Book> {
    Box::new(DenseBook::with_config(
        Limits::default(),
        DenseConfig {
            window_ticks: 64,
            order_capacity: 4,
        },
    ))
}

macro_rules! for_each_book {
    ($($case:ident),* $(,)?) => {
        $(
            mod $case {
                #[test]
                fn reference() {
                    super::$case(super::reference_book);
                }
                #[test]
                fn baseline() {
                    super::$case(super::baseline);
                }
                #[test]
                fn dense() {
                    super::$case(super::dense);
                }
                #[test]
                fn dense_small_window() {
                    super::$case(super::dense_small_window);
                }
            }
        )*
    };
}

for_each_book!(
    none_trades_with_own_orders,
    other_accounts_trade_normally,
    cancel_newest_stops_at_first_own_maker,
    cancel_newest_emits_no_delta_for_an_untouched_level,
    cancel_oldest_sweeps_through_own_makers,
    cancel_oldest_remainder_rests_or_runs_out,
    cancel_both_cancels_maker_then_aggressor,
    market_aggressor_stopped_reports_self_trade,
    amend_into_own_orders_uses_the_orders_mode,
    self_trade_cancels_free_their_ids,
    filled_aggressor_never_reaches_own_order,
);

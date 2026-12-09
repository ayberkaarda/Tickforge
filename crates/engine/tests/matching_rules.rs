//! Hand-written cases for the less obvious rules in `docs/PROTOCOL.md`
//! ("Matching rules"): the validation order, the up-front level headroom check
//! and the equal-quantity amend. The property tests only show that the books
//! agree with the reference engine; these pin the rules themselves, so a
//! misreading shared by all of them would still fail here.
//!
//! Every case runs against the reference engine, `BaselineBook`, `DenseBook`
//! and a `DenseBook` with a 64-tick window.

mod reference;

use engine::{
    AccountId, BaselineBook, Book, Command, DenseBook, DenseConfig, Event, Limits, OrderId,
    OrderKind, Price, Qty, RejectReason, Side, StpMode,
};
use reference::ReferenceBook;

use RejectReason::{
    DuplicateId, NonPositivePrice, NonPositiveQty, PriceOutOfRange, QtyTooLarge, UnknownId,
};
use Side::{Buy, Sell};

const MAX: i64 = i64::MAX;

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

fn amend(id: u64, price: Option<i64>, qty: i64) -> Command {
    Command::Amend {
        id: OrderId(id),
        new_price: price.map(Price),
        new_qty: Qty(qty),
    }
}

fn cancel(id: u64) -> Command {
    Command::Cancel { id: OrderId(id) }
}

fn run(book: &mut dyn Book, cmd: Command) -> Vec<Event> {
    let mut out = Vec::new();
    book.process(cmd, &mut out);
    book.check_invariants().expect("invariants hold");
    out
}

fn queue_ids(book: &dyn Book, side: Side, price: i64) -> Vec<u64> {
    book.queue(side, Price(price))
        .iter()
        .map(|o| o.id.0)
        .collect()
}

/// `cmd` must be refused with `reason` as its only event, leaving the book as it was.
fn assert_rejected(book: &mut dyn Book, cmd: Command, reason: RejectReason) {
    let id = match cmd {
        Command::NewOrder { id, .. } | Command::Cancel { id } | Command::Amend { id, .. } => id,
    };
    let before = book.depth(usize::MAX);
    let events = run(book, cmd);
    assert_eq!(events, vec![Event::Rejected { id, reason }], "{cmd:?}");
    assert_eq!(book.depth(usize::MAX), before, "book changed by {cmd:?}");
}

// ------------------------------------------------------------------ rule cases

/// Validation rules 1-3: id, then quantity, then price; the first failure wins.
fn validation_order(make: fn(Limits) -> Box<dyn Book>) {
    let mut book = make(Limits {
        max_qty: Qty(100),
        max_price: Price(1_000),
    });
    run(&mut *book, limit(1, Buy, 500, 10));

    // Rule 1 before everything.
    assert_rejected(&mut *book, limit(1, Buy, 0, 0), DuplicateId);
    assert_rejected(&mut *book, market(1, Sell, 0), DuplicateId);
    assert_rejected(&mut *book, amend(9, Some(0), 0), UnknownId);
    assert_rejected(&mut *book, cancel(9), UnknownId);

    // Rule 2 before rule 3, and `<= 0` before `> max_qty`.
    assert_rejected(&mut *book, limit(2, Buy, 0, 0), NonPositiveQty);
    assert_rejected(&mut *book, limit(2, Buy, 5_000, -5), NonPositiveQty);
    assert_rejected(&mut *book, limit(2, Buy, 0, 101), QtyTooLarge);
    assert_rejected(&mut *book, limit(2, Buy, 5_000, 101), QtyTooLarge);
    assert_rejected(&mut *book, market(2, Buy, 101), QtyTooLarge);

    // Rule 3: `<= 0` before `> max_price`.
    assert_rejected(&mut *book, limit(2, Buy, 0, 5), NonPositivePrice);
    assert_rejected(&mut *book, limit(2, Buy, -1, 5), NonPositivePrice);
    assert_rejected(&mut *book, limit(2, Buy, 1_001, 5), PriceOutOfRange);

    // The same order for amends, on the new values.
    assert_rejected(&mut *book, amend(1, Some(0), 0), NonPositiveQty);
    assert_rejected(&mut *book, amend(1, Some(0), 101), QtyTooLarge);
    assert_rejected(&mut *book, amend(1, None, 101), QtyTooLarge);
    assert_rejected(&mut *book, amend(1, Some(0), 5), NonPositivePrice);
    assert_rejected(&mut *book, amend(1, Some(1_001), 5), PriceOutOfRange);
    assert_eq!(book.order(OrderId(1)).map(|o| o.qty), Some(Qty(10)));
}

/// Rule 4 comes last: a bad price is reported even when the level is full.
fn headroom_is_checked_after_price(make: fn(Limits) -> Box<dyn Book>) {
    let mut book = make(Limits {
        max_qty: Qty(MAX),
        max_price: Price(1_000),
    });
    run(&mut *book, limit(1, Buy, 500, MAX - 5));
    assert_rejected(&mut *book, limit(2, Buy, 1_001, 10), PriceOutOfRange);
    assert_rejected(&mut *book, limit(2, Buy, 0, 10), NonPositivePrice);
    assert_rejected(&mut *book, limit(2, Buy, 500, 0), NonPositiveQty);
    assert_rejected(&mut *book, limit(2, Buy, 500, 10), QtyTooLarge);
}

/// Rule 4 counts the full new quantity at the order's own level, up front.
fn headroom_uses_full_qty_up_front(make: fn(Limits) -> Box<dyn Book>) {
    let mut book = make(Limits {
        max_qty: Qty(MAX),
        max_price: Price(1_000_000),
    });
    run(&mut *book, limit(1, Buy, 100, MAX - 5));

    // One lot too many for the level: refused before anything happens.
    assert_rejected(&mut *book, limit(2, Buy, 100, 6), QtyTooLarge);
    // Exactly filling the level is fine.
    let ev = run(&mut *book, limit(2, Buy, 100, 5));
    assert_eq!(
        ev.last(),
        Some(&Event::BookDelta {
            side: Buy,
            price: Price(100),
            qty: Qty(MAX),
        })
    );

    // Amend at the same price: the order's own size leaves the level first.
    assert_rejected(&mut *book, amend(2, None, 6), QtyTooLarge);
    assert_rejected(&mut *book, amend(2, Some(100), 6), QtyTooLarge);
    assert_eq!(run(&mut *book, amend(2, None, 4)).len(), 2);
    // Amend to a full level at another price: its whole new size must fit.
    run(&mut *book, limit(3, Buy, 99, 2));
    assert_rejected(&mut *book, amend(3, Some(100), 2), QtyTooLarge);
    assert_eq!(run(&mut *book, amend(3, Some(100), 1)).len(), 3);

    // A huge order that crosses is accepted: its own level is empty (the book
    // is never crossed), so the full quantity fits and it trades normally.
    run(&mut *book, limit(4, Sell, 101, 10));
    let ev = run(&mut *book, limit(5, Buy, 101, MAX - 1));
    assert_eq!(
        ev,
        vec![
            Event::Accepted {
                id: OrderId(5),
                side: Buy,
                kind: OrderKind::Limit { price: Price(101) },
                qty: Qty(MAX - 1),
            },
            Event::Trade {
                maker_id: OrderId(4),
                taker_id: OrderId(5),
                price: Price(101),
                qty: Qty(10),
                aggressor: Buy,
            },
            Event::BookDelta {
                side: Sell,
                price: Price(101),
                qty: Qty(0),
            },
            Event::BookDelta {
                side: Buy,
                price: Price(101),
                qty: Qty(MAX - 11),
            },
        ]
    );
    // Now that level is nearly full too: 12 more lots do not fit.
    assert_rejected(&mut *book, limit(6, Buy, 101, 12), QtyTooLarge);
}

/// An amend to the same price and the same open quantity is a no-op that keeps
/// priority and emits `Amended` with no `BookDelta`.
fn equal_qty_amend_is_a_no_op(make: fn(Limits) -> Box<dyn Book>) {
    let mut book = make(Limits::default());
    run(&mut *book, limit(1, Buy, 100, 5));
    run(&mut *book, limit(2, Buy, 100, 3));
    let kept = |qty| {
        vec![Event::Amended {
            id: OrderId(1),
            side: Buy,
            price: Price(100),
            qty: Qty(qty),
            priority_kept: true,
        }]
    };

    assert_eq!(run(&mut *book, amend(1, None, 5)), kept(5));
    assert_eq!(run(&mut *book, amend(1, Some(100), 5)), kept(5));
    assert_eq!(queue_ids(&*book, Buy, 100), vec![1, 2]);

    // The open quantity is what counts after a partial fill.
    run(&mut *book, market(3, Sell, 2));
    assert_eq!(book.order(OrderId(1)).map(|o| o.qty), Some(Qty(3)));
    assert_eq!(run(&mut *book, amend(1, None, 3)), kept(3));
    assert_eq!(queue_ids(&*book, Buy, 100), vec![1, 2]);

    // Order 1 still trades first.
    let ev = run(&mut *book, market(4, Sell, 1));
    assert!(matches!(
        ev[1],
        Event::Trade {
            maker_id: OrderId(1),
            ..
        }
    ));

    // A single-order level behaves the same.
    run(&mut *book, limit(5, Sell, 200, 7));
    assert_eq!(
        run(&mut *book, amend(5, None, 7)),
        vec![Event::Amended {
            id: OrderId(5),
            side: Sell,
            price: Price(200),
            qty: Qty(7),
            priority_kept: true,
        }]
    );
}

// ------------------------------------------------------------------ books

fn reference_book(limits: Limits) -> Box<dyn Book> {
    Box::new(ReferenceBook::with_limits(limits))
}

fn baseline(limits: Limits) -> Box<dyn Book> {
    Box::new(BaselineBook::with_limits(limits))
}

fn dense(limits: Limits) -> Box<dyn Book> {
    Box::new(DenseBook::with_limits(limits))
}

fn dense_small_window(limits: Limits) -> Box<dyn Book> {
    Box::new(DenseBook::with_config(
        limits,
        DenseConfig {
            window_ticks: 64,
            order_capacity: 16,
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
    validation_order,
    headroom_is_checked_after_price,
    headroom_uses_full_qty_up_front,
    equal_qty_amend_is_a_no_op,
);

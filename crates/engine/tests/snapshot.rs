//! Book snapshots: `Book::resting_orders` is the complete matching state.
//!
//! A seeded stream is cut at several points. At each cut the resting orders of
//! every book implementation are listed, each list is rebuilt into every
//! implementation with `Book::from_resting`, and the rest of the stream is run
//! through the original and the rebuilt books. They must emit identical events
//! and end with identical resting orders.

use engine::replay::CommandGen;
use engine::{
    BaselineBook, Book, Command, DenseBook, DenseConfig, Event, Limits, OrderId, OrderKind, Price,
    Qty, RestingOrder, Side, StpMode,
};

const SEED: u64 = 0x5a17_0000_0000_0001;
const COMMANDS: usize = if cfg!(debug_assertions) {
    3_000
} else {
    60_000
};

fn narrow() -> DenseBook {
    DenseBook::with_config(
        Limits::default(),
        DenseConfig {
            window_ticks: 64,
            order_capacity: 16,
        },
    )
}

fn run<B: Book>(book: &mut B, commands: &[Command]) -> Vec<Event> {
    let mut all = Vec::new();
    let mut out = Vec::new();
    for &cmd in commands {
        out.clear();
        book.process(cmd, &mut out);
        all.extend_from_slice(&out);
    }
    all
}

/// Runs `tail` through `original` and through a book rebuilt from its
/// snapshot, and checks they behave the same.
fn check_restore<B: Book, R: Book>(name: &str, original: &B, tail: &[Command]) {
    let snapshot = original.resting_orders();
    let restored = R::from_resting(Limits::default(), &snapshot)
        .unwrap_or_else(|e| panic!("{name}: restore failed: {}", e.0));
    assert_eq!(restored.depth(10), original.depth(10), "{name}: depth");

    let mut replica = R::from_resting(Limits::default(), &snapshot).expect("restore");
    let mut reference = B::from_resting(Limits::default(), &snapshot).expect("restore");
    let expected = run(&mut reference, tail);
    let got = run(&mut replica, tail);
    assert_eq!(got, expected, "{name}: events after restore differ");
    assert_eq!(
        replica.resting_orders(),
        reference.resting_orders(),
        "{name}: final state differs"
    );
    restored.check_invariants().expect("invariants");
}

#[test]
fn snapshot_restores_every_implementation_at_every_cut() {
    let commands: Vec<Command> = CommandGen::new(SEED)
        .with_self_trade(4)
        .take(COMMANDS)
        .collect();
    let cuts = [0, 1, 7, COMMANDS / 5, COMMANDS / 2, COMMANDS - 1, COMMANDS];

    let mut baseline = BaselineBook::new();
    let mut dense = DenseBook::new();
    let mut tight = narrow();
    let mut done = 0;
    for &cut in &cuts {
        run(&mut baseline, &commands[done..cut]);
        run(&mut dense, &commands[done..cut]);
        run(&mut tight, &commands[done..cut]);
        done = cut;

        let snap = baseline.resting_orders();
        assert_eq!(
            dense.resting_orders(),
            snap,
            "dense lists orders differently"
        );
        assert_eq!(
            tight.resting_orders(),
            snap,
            "narrow dense lists orders differently"
        );

        let tail = &commands[cut..];
        check_restore::<BaselineBook, BaselineBook>("baseline->baseline", &baseline, tail);
        check_restore::<BaselineBook, DenseBook>("baseline->dense", &baseline, tail);
        check_restore::<DenseBook, BaselineBook>("dense->baseline", &dense, tail);
        check_restore::<DenseBook, DenseBook>("dense->dense", &dense, tail);
    }
    assert!(baseline.order_count() > 0, "stream should leave a book");
}

#[test]
fn resting_orders_are_in_priority_order() {
    let mut book = DenseBook::new();
    let mut out = Vec::new();
    let mut add = |id: u64, side: Side, price: i64| {
        book.process(
            Command::NewOrder {
                id: OrderId(id),
                side,
                kind: OrderKind::Limit {
                    price: Price(price),
                },
                qty: Qty(1),
                account: engine::AccountId(0),
                stp: StpMode::None,
            },
            &mut out,
        );
    };
    add(1, Side::Buy, 99);
    add(2, Side::Buy, 100);
    add(3, Side::Buy, 99);
    add(4, Side::Sell, 102);
    add(5, Side::Sell, 101);
    add(6, Side::Sell, 101);
    let ids: Vec<u64> = book.resting_orders().iter().map(|o| o.id.0).collect();
    assert_eq!(ids, [2, 1, 3, 5, 6, 4]);
}

#[test]
fn from_resting_refuses_a_crossed_or_invalid_snapshot() {
    let order = |id: u64, side: Side, price: i64| RestingOrder {
        id: OrderId(id),
        side,
        price: Price(price),
        qty: Qty(1),
        account: engine::AccountId(0),
        stp: StpMode::None,
    };
    let crossed = [order(1, Side::Buy, 101), order(2, Side::Sell, 100)];
    assert!(DenseBook::from_resting(Limits::default(), &crossed).is_err());
    assert!(BaselineBook::from_resting(Limits::default(), &crossed).is_err());

    let duplicate = [order(1, Side::Buy, 100), order(1, Side::Buy, 99)];
    assert!(DenseBook::from_resting(Limits::default(), &duplicate).is_err());

    let out_of_order = [order(1, Side::Buy, 99), order(2, Side::Buy, 100)];
    assert!(DenseBook::from_resting(Limits::default(), &out_of_order).is_err());
}

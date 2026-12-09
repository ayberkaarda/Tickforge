//! `DenseBook` against `BaselineBook` at the top of the price range.
//!
//! `Limits` is public and permissive limits are supported (see the level total
//! overflow tests), so prices up to `i64::MAX` can reach the book. The dense
//! window must then sit just below `i64::MAX` without its end (`base + len`)
//! overflowing.

use engine::{
    AccountId, BaselineBook, Book, Command, DenseBook, DenseConfig, Event, Limits, OrderId,
    OrderKind, Price, Qty, Side, StpMode,
};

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

fn permissive() -> Limits {
    Limits {
        max_qty: Qty(1_000_000),
        max_price: Price(i64::MAX),
    }
}

fn replay(dense: &mut DenseBook, cmds: &[Command]) {
    let mut base = BaselineBook::with_limits(dense.limits());
    for (n, &cmd) in cmds.iter().enumerate() {
        let (mut got, mut want): (Vec<Event>, Vec<Event>) = (Vec::new(), Vec::new());
        dense.process(cmd, &mut got);
        base.process(cmd, &mut want);
        assert_eq!(got, want, "command {n}: {cmd:?}");
        assert_eq!(dense.check_invariants(), Ok(()), "command {n}: {cmd:?}");
        assert_eq!(
            dense.depth(usize::MAX),
            Book::depth(&base, usize::MAX),
            "command {n}: {cmd:?}\n{dense:?}"
        );
    }
}

/// Real bug if it fails: the first order at `i64::MAX` centres the window so
/// that `base + len` overflows (debug: arithmetic overflow panic in the
/// re-centre; release: the wrapped window end makes the fallback map look
/// inside and outside the window at once).
#[test]
fn orders_at_the_top_of_the_price_range_match_the_baseline() {
    let mut dense = DenseBook::with_config(
        permissive(),
        DenseConfig {
            window_ticks: 64,
            order_capacity: 8,
        },
    );
    replay(
        &mut dense,
        &[
            limit(1, Side::Sell, i64::MAX, 3),
            limit(2, Side::Sell, i64::MAX - 1, 2),
            limit(3, Side::Buy, 1, 5),
            limit(4, Side::Buy, i64::MAX - 100, 1),
            Command::Cancel { id: OrderId(4) },
            limit(5, Side::Buy, i64::MAX - 1, 4),
        ],
    );
}

/// Same top-of-range prices reached after the window is already placed low,
/// so the first overflowing step is a re-centre with resting orders.
#[test]
fn market_gapping_to_the_top_of_the_range_matches_the_baseline() {
    let mut dense = DenseBook::with_config(permissive(), DenseConfig::default());
    replay(
        &mut dense,
        &[
            limit(1, Side::Buy, 100, 1),
            limit(2, Side::Sell, 102, 1),
            Command::Cancel { id: OrderId(1) },
            Command::Cancel { id: OrderId(2) },
            limit(3, Side::Buy, 50, 1),
            limit(4, Side::Sell, i64::MAX - 10, 1),
            Command::Cancel { id: OrderId(3) },
            limit(5, Side::Sell, i64::MAX - 20, 1),
            limit(6, Side::Buy, 7, 1),
        ],
    );
}

/// Inside the default limits (1e12 ticks) nothing overflows: guard the
/// supported range at its top end.
#[test]
fn orders_at_the_default_max_price_match_the_baseline() {
    let max = Limits::default().max_price.0;
    let mut dense = DenseBook::with_config(
        Limits::default(),
        DenseConfig {
            window_ticks: 64,
            order_capacity: 8,
        },
    );
    replay(
        &mut dense,
        &[
            limit(1, Side::Sell, max, 3),
            limit(2, Side::Buy, 1, 5),
            limit(3, Side::Buy, max - 1, 1),
            limit(4, Side::Sell, max - 40, 1),
            Command::Amend {
                id: OrderId(2),
                new_price: Some(Price(max - 2)),
                new_qty: Qty(2),
            },
            Command::Cancel { id: OrderId(3) },
            limit(5, Side::Sell, 2, 9),
        ],
    );
}

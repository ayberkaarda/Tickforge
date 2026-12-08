//! Edge cases of the maker and whale strategies, driven through the
//! `Strategy` trait without a gateway.

use std::time::Duration;

use bots::bot::Strategy;
use bots::maker::Maker;
use bots::md::Top;
use bots::quoting::QuoteParams;
use bots::rng::Rng;
use bots::taker::Whale;
use bots::{Account, BotKind};
use engine::Side;
use gateway::protocol::{BinClientMsg, ExecReport, Level, ReportKind};
use tokio::sync::watch;
use tokio::time::Instant;

fn params() -> QuoteParams {
    QuoteParams {
        half_spread: 2.0,
        level_step: 1,
        levels: 1,
        base_qty: 10,
        qty_step: 0,
        skew_per_lot: 0.0,
        max_inventory: 100,
    }
}

fn ack(client_order_id: u64, order_id: u64, side: Side, price: i64, qty: i64) -> ExecReport {
    ExecReport {
        kind: ReportKind::Ack,
        order_id: Some(order_id),
        client_order_id,
        side: Some(side),
        price: Some(price),
        last_qty: 0,
        leaves_qty: qty,
        reason: None,
        engine_seq: 1,
    }
}

fn new_orders(out: &[BinClientMsg]) -> Vec<(u64, Side, i64, i64)> {
    out.iter()
        .filter_map(|m| match m {
            BinClientMsg::NewOrder(o) => Some((o.client_order_id, o.side, o.price?, o.qty)),
            _ => None,
        })
        .collect()
}

/// An ack that arrives after the maker gave up on the request (3 s) leaves an
/// order resting that no slot tracks: the maker should cancel it.
#[test]
fn late_ack_after_stale_expiry_is_not_orphaned() {
    let (_fair_tx, fair) = watch::channel(100.0);
    let account = Account::new("m".into(), BotKind::Maker);
    let mut m = Maker::with_params(
        params(),
        Duration::from_millis(500),
        100.0,
        fair,
        account,
        Rng::new(1),
    );
    let t0 = Instant::now();
    m.on_connect(t0);
    let mut out = Vec::new();
    m.on_timer(t0, &mut out);
    let first = new_orders(&out);
    assert_eq!(first.len(), 2, "one bid and one ask");

    // No answer for over 3 s: the slots expire and are re-quoted.
    let t1 = t0 + Duration::from_millis(3100);
    out.clear();
    m.on_timer(t1, &mut out);
    let second = new_orders(&out);
    assert_eq!(second.len(), 2, "slots re-quoted after expiry");

    // Now the original requests are acknowledged (slow engine), then the new ones.
    let mut sink = Vec::new();
    for (i, &(cid, side, price, qty)) in first.iter().enumerate() {
        m.on_report(&ack(cid, 500 + i as u64, side, price, qty), t1, &mut sink);
    }
    for (i, &(cid, side, price, qty)) in second.iter().enumerate() {
        m.on_report(&ack(cid, 600 + i as u64, side, price, qty), t1, &mut sink);
    }

    // Ten more seconds of timer ticks: the orphans 500/501 must be cancelled.
    let mut later = Vec::new();
    let mut now = t1;
    while now < t1 + Duration::from_secs(10) {
        now = m.next_wake().max(now + Duration::from_millis(1));
        m.on_timer(now, &mut later);
    }
    // The cancel may go out with the late ack itself or on a later tick.
    let cancelled_orphans = sink
        .iter()
        .chain(&later)
        .filter(
            |msg| matches!(msg, BinClientMsg::Cancel(c) if c.order_id == 500 || c.order_id == 501),
        )
        .count();
    assert_eq!(
        cancelled_orphans, 2,
        "late-acked orders 500/501 rest untracked on the book"
    );
}

/// The whale has no message budget: a tiny interval (accepted by the config)
/// turns it into a stream of market sweeps.
#[test]
fn whale_rate_is_bounded_with_a_tiny_interval() {
    let lv = |price, qty| Level { price, qty };
    let top = Top {
        bids: (0..10).map(|i| lv(99 - i, 50)).collect(),
        asks: (0..10).map(|i| lv(101 + i, 50)).collect(),
        live: true,
    };
    let (_md_tx, md) = watch::channel(top);
    let account = Account::new("w".into(), BotKind::Whale);
    let mut w = Whale::new(Duration::from_millis(1), md, account, Rng::new(5));
    let t0 = Instant::now();
    w.on_connect(t0);
    let mut out = Vec::new();
    let mut now = t0;
    while now < t0 + Duration::from_secs(1) {
        now = w.next_wake();
        w.on_timer(now, &mut out);
    }
    assert!(out.len() <= 100, "{} whale sweeps in one second", out.len());
}

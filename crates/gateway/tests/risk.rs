//! Pre-trade risk checks and self-trade prevention, end to end.

mod common;

use axum::http::StatusCode;
use common::{start, Ws};
use engine::Side;
use gateway::protocol::{
    BinClientMsg, BinServerMsg, ExecReport, NewOrderReq, OrderType, Reason, ReportKind, ServerMsg,
    StatsResponse, StpMode,
};
use gateway::{GatewayConfig, RiskConfig};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn config(risk: RiskConfig) -> GatewayConfig {
    GatewayConfig {
        risk,
        ..GatewayConfig::default()
    }
}

async fn report(ws: &mut Ws) -> ExecReport {
    match ws.recv().await {
        ServerMsg::ExecReport(r) => r,
        other => panic!("expected exec report, got {other:?}"),
    }
}

fn limit(cid: u64, side: &str, price: i64, qty: i64) -> Value {
    json!({"type": "new_order", "client_order_id": cid, "side": side, "order_type": "limit", "price": price, "qty": qty})
}

fn market(cid: u64, side: &str, qty: i64) -> Value {
    json!({"type": "new_order", "client_order_id": cid, "side": side, "order_type": "market", "qty": qty})
}

/// Sends an order that must be acked; returns its order id.
async fn rest_on(ws: &mut Ws, msg: Value) -> u64 {
    ws.send_json(msg).await;
    let ack = report(ws).await;
    assert_eq!(ack.kind, ReportKind::Ack, "{ack:?}");
    ack.order_id.unwrap()
}

/// Sends a request that must be rejected for `reason` before any id is used.
async fn rejected(ws: &mut Ws, msg: Value, reason: Reason) -> ExecReport {
    ws.send_json(msg).await;
    let r = report(ws).await;
    assert_eq!(
        (r.kind, r.reason),
        (ReportKind::Rejected, Some(reason)),
        "{r:?}"
    );
    assert_eq!(r.engine_seq, 0, "gateway-local reject: {r:?}");
    r
}

async fn cancel(ws: &mut Ws, order_id: u64) {
    ws.send_json(json!({"type": "cancel", "order_id": order_id}))
        .await;
    let r = report(ws).await;
    assert_eq!(r.kind, ReportKind::Cancelled, "{r:?}");
}

async fn stats(srv: &common::TestServer) -> StatsResponse {
    let (status, body) = srv.rest("GET", "/stats", None).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_value(body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn order_size_limit_applies_to_new_orders_amends_and_rest() {
    let srv = start(config(RiskConfig {
        max_order_size: 10,
        ..RiskConfig::disabled()
    }))
    .await;
    let mut ws = srv.ws("/ws").await;
    let r = rejected(&mut ws, limit(1, "buy", 100, 11), Reason::MaxOrderSize).await;
    assert_eq!((r.order_id, r.client_order_id), (None, 1));
    let id = rest_on(&mut ws, limit(2, "buy", 100, 10)).await;
    let r = rejected(
        &mut ws,
        json!({"type": "amend", "order_id": id, "qty": 11}),
        Reason::MaxOrderSize,
    )
    .await;
    assert_eq!((r.order_id, r.client_order_id), (Some(id), 2));
    rejected(&mut ws, market(3, "sell", 11), Reason::MaxOrderSize).await;

    let (status, body) = srv
        .rest(
            "POST",
            "/orders",
            Some(json!({"client_order_id": 4, "side": "sell", "order_type": "limit", "price": 100, "qty": 11})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reports"][0]["reason"], "max_order_size");

    let s = stats(&srv).await;
    assert_eq!(s.rejects["max_order_size"], 4);
    assert_eq!(s.rejects["position_limit"], 0);
    assert!(!s.rejects.contains_key("user_requested"));
    assert_eq!(srv.state.stats().rejects(Reason::MaxOrderSize), 4);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notional_limit_uses_limit_price_or_estimated_sweep_cost() {
    let srv = start(config(RiskConfig {
        max_notional: 1_000,
        ..RiskConfig::disabled()
    }))
    .await;
    let mut maker = srv.ws("/ws").await;
    let mut taker = srv.ws("/ws").await;
    rejected(&mut maker, limit(1, "sell", 101, 10), Reason::MaxNotional).await;
    rest_on(&mut maker, limit(2, "sell", 100, 5)).await;
    rest_on(&mut maker, limit(3, "sell", 150, 5)).await;
    // 5 x 100 + 4 x 150 = 1100.
    rejected(&mut taker, market(4, "buy", 9), Reason::MaxNotional).await;
    // 5 x 100 + 3 x 150 = 950.
    taker.send_json(market(5, "buy", 8)).await;
    assert_eq!(report(&mut taker).await.kind, ReportKind::Ack);
    let mut filled = 0;
    while filled < 8 {
        let r = report(&mut taker).await;
        assert!(matches!(r.kind, ReportKind::Fill | ReportKind::PartialFill));
        filled += r.last_qty;
    }
    assert_eq!(report(&mut maker).await.kind, ReportKind::Fill);
    assert_eq!(report(&mut maker).await.kind, ReportKind::PartialFill);
    // Amend: the new quantity at the (current or new) price.
    let b = rest_on(&mut maker, limit(6, "sell", 200, 5)).await;
    rejected(
        &mut maker,
        json!({"type": "amend", "order_id": b, "qty": 6}),
        Reason::MaxNotional,
    )
    .await;
    rejected(
        &mut maker,
        json!({"type": "amend", "order_id": b, "price": 300, "qty": 4}),
        Reason::MaxNotional,
    )
    .await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn price_band_follows_mid_then_last_trade_and_guards_market_sweeps() {
    let srv = start(config(RiskConfig {
        price_band_bps: 1_000, // 10%
        price_band_ticks: 1,
        ..RiskConfig::disabled()
    }))
    .await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;
    // A third account quotes both sides, so trades between a and b qualify.
    let mut c = srv.ws("/ws").await;

    // Empty book, no trade: no reference, no band. Then a one-sided book:
    // still no reference.
    rest_on(&mut c, limit(1, "sell", 5_000, 1)).await;
    rest_on(&mut a, limit(2, "sell", 105, 5)).await;

    // Two-sided book 95 / 105: reference is the mid, 100 (band 90..=110).
    let bid = rest_on(&mut c, limit(3, "buy", 95, 5)).await;
    rejected(&mut b, limit(4, "buy", 89, 1), Reason::PriceBand).await;
    rejected(&mut b, limit(5, "sell", 111, 1), Reason::PriceBand).await;
    let low = rest_on(&mut b, limit(6, "buy", 90, 1)).await;
    cancel(&mut b, low).await;

    // A trade at 105 does not move it while the book is two-sided.
    b.send_json(limit(7, "buy", 105, 1)).await;
    assert_eq!(report(&mut b).await.kind, ReportKind::Ack);
    assert_eq!(report(&mut b).await.kind, ReportKind::Fill);
    assert_eq!(report(&mut a).await.kind, ReportKind::PartialFill);
    let ok = rest_on(&mut b, limit(8, "sell", 110, 1)).await;
    rejected(
        &mut b,
        json!({"type": "amend", "order_id": ok, "price": 111, "qty": 1}),
        Reason::PriceBand,
    )
    .await;
    cancel(&mut b, ok).await;

    // Market orders: the estimated sweep must stay in the band. Asks: 105 x4,
    // 5000 x1. Four lots stay at 105; a fifth would reach 5000.
    let before = srv.server_book().0;
    rejected(&mut b, market(9, "buy", 5), Reason::PriceBand).await;
    assert_eq!(srv.server_book().0, before, "rejected sweep left the book");
    b.send_json(market(10, "buy", 4)).await;
    assert_eq!(report(&mut b).await.kind, ReportKind::Ack);
    let fill = report(&mut b).await;
    assert_eq!((fill.kind, fill.price), (ReportKind::Fill, Some(105)));

    assert_eq!(report(&mut a).await.kind, ReportKind::Fill);
    // One-sided book again: the reference is the last trade, 105 (95..=115).
    cancel(&mut c, bid).await;
    rejected(&mut b, limit(11, "buy", 94, 1), Reason::PriceBand).await;
    rest_on(&mut b, limit(12, "buy", 95, 1)).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_quotes_use_configured_reference() {
    for configured in [false, true] {
        let mut c = GatewayConfig::default();
        c.apply_risk_env(|key| {
            (configured && key == "TICKFORGE_RISK_REFERENCE_PRICE").then(|| "10000".to_owned())
        });
        let srv = start(c).await;
        let mut maker = srv.ws("/ws").await;
        let mut other = srv.ws("/ws").await;

        if configured {
            rejected(
                &mut maker,
                limit(1, "sell", 1_000_001, 1),
                Reason::PriceBand,
            )
            .await;
            rest_on(&mut maker, limit(2, "sell", 10_001, 1)).await;
            rejected(&mut maker, limit(3, "buy", 999_999, 1), Reason::PriceBand).await;
            rest_on(&mut other, limit(4, "buy", 9_999, 1)).await;
        } else {
            rest_on(&mut maker, limit(1, "sell", 1_000_001, 1)).await;
            rest_on(&mut maker, limit(2, "buy", 999_999, 1)).await;
            rejected(&mut other, limit(3, "buy", 9_999, 1), Reason::PriceBand).await;
        }
        srv.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t5_single_account_cannot_walk_the_mid_past_the_reference() {
    let srv = start(config(RiskConfig {
        reference_price: Some(10_000),
        ..RiskConfig::default()
    }))
    .await;
    let mut walker = srv.ws("/ws").await;
    let mut ask = rest_on(&mut walker, limit(1, "sell", 10_001, 1)).await;
    let mut bid = rest_on(&mut walker, limit(2, "buy", 9_999, 1)).await;

    // Step the ask to the band edge and bring the bid up just below it.
    // The cancels also let the bridge process the preceding book updates.
    for (cid, ask_price, bid_price) in [(3, 10_500, 10_499), (5, 11_023, 11_022)] {
        let next_ask = rest_on(&mut walker, limit(cid, "sell", ask_price, 1)).await;
        cancel(&mut walker, ask).await;
        ask = next_ask;
        let next_bid = rest_on(&mut walker, limit(cid + 1, "buy", bid_price, 1)).await;
        cancel(&mut walker, bid).await;
        bid = next_bid;
    }

    // The book's raw mid is 11,022, but the band must still allow 10,000.
    let mut honest = srv.ws("/ws").await;
    honest.send_json(limit(1, "buy", 10_000, 10)).await;
    let r = report(&mut honest).await;
    assert_eq!((r.kind, r.reason), (ReportKind::Ack, None), "{r:?}");
    rejected(&mut walker, limit(7, "sell", 11_573, 1), Reason::PriceBand).await;
    srv.stop().await;
}

/// Band half-width around `price` under the default risk settings.
fn default_band(price: i64) -> i64 {
    (price * 500 / 10_000).max(50)
}

/// Sends an order and returns its id if it was acked, `None` if rejected.
async fn try_rest(ws: &mut Ws, msg: Value) -> Option<u64> {
    ws.send_json(msg).await;
    let r = report(ws).await;
    match r.kind {
        ReportKind::Ack => r.order_id,
        ReportKind::Rejected => None,
        _ => panic!("unexpected report {r:?}"),
    }
}

/// One round of an anchor walk from `anchor`: `walker` quotes at the top of
/// the band, `quoter` (if any) holds a bid and a higher ask, then `walker`
/// pushes its ask one band further and `lifter` lifts it. Returns the trade
/// price, or `None` once the gateway refuses one of the quotes.
async fn walk_round(
    walker: &mut Ws,
    lifter: &mut Ws,
    mut quoter: Option<&mut Ws>,
    anchor: i64,
    cid: &mut u64,
) -> Option<i64> {
    let mut next = || {
        *cid += 1;
        *cid
    };
    let ask1_price = anchor + default_band(anchor);
    let ask1 = try_rest(walker, limit(next(), "sell", ask1_price, 1)).await?;
    let bid_price = ask1_price - 1;
    let top = bid_price + default_band(bid_price);
    let (bid, cover) = match quoter.as_deref_mut() {
        Some(q) => {
            let bid = try_rest(q, limit(next(), "buy", bid_price, 1)).await?;
            let cover = try_rest(q, limit(next(), "sell", top, 1)).await?;
            (bid, Some(cover))
        }
        None => (
            try_rest(walker, limit(next(), "buy", bid_price, 1)).await?,
            None,
        ),
    };
    let ask2 = top - 1;
    try_rest(walker, limit(next(), "sell", ask2, 1)).await?;
    cancel(walker, ask1).await;
    assert!(try_rest(lifter, limit(next(), "buy", ask2, 1))
        .await
        .is_some());
    let fill = report(lifter).await;
    assert_eq!((fill.kind, fill.price), (ReportKind::Fill, Some(ask2)));
    assert_eq!(report(walker).await.kind, ReportKind::Fill);
    match quoter {
        Some(q) => {
            cancel(q, bid).await;
            cancel(q, cover.unwrap()).await;
        }
        None => cancel(walker, bid).await,
    }
    Some(ask2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn colluding_accounts_cannot_walk_the_anchor_on_an_empty_book() {
    let srv = start(config(RiskConfig {
        reference_price: Some(10_000),
        ..RiskConfig::default()
    }))
    .await;
    let mut x = srv.ws("/ws").await;
    let mut y = srv.ws("/ws").await;
    let (mut anchor, mut cid) = (10_000, 0);
    for _ in 0..3 {
        match walk_round(&mut x, &mut y, None, anchor, &mut cid).await {
            Some(price) => anchor = price,
            None => break,
        }
    }

    // The book is empty again: the band is still the opening one.
    let mut honest = srv.ws("/ws").await;
    rest_on(&mut honest, limit(1, "buy", 10_000, 1)).await;
    rejected(&mut honest, limit(2, "sell", 10_501, 1), Reason::PriceBand).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trades_cannot_walk_the_anchor_past_the_reference_collar() {
    let srv = start(config(RiskConfig {
        reference_price: Some(10_000),
        ..RiskConfig::default()
    }))
    .await;
    let mut h = srv.ws("/ws").await;
    let mut x = srv.ws("/ws").await;
    let mut y = srv.ws("/ws").await;
    // With a third account quoting both sides, the trades qualify.
    let (mut anchor, mut cid) = (10_000, 0);
    for _ in 0..3 {
        match walk_round(&mut x, &mut y, Some(&mut h), anchor, &mut cid).await {
            Some(price) => anchor = price,
            None => break,
        }
    }
    assert!(anchor > 11_000, "the first round's trade qualified");

    // The default collar is 20% of 10,000: the anchor stops at 12,000, whose
    // band reaches 12,600.
    let mut honest = srv.ws("/ws").await;
    rejected(&mut honest, limit(1, "buy", 12_601, 1), Reason::PriceBand).await;
    rest_on(&mut honest, limit(2, "buy", 12_600, 1)).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_self_trade_cancel_does_not_count_as_another_accounts_quote() {
    let srv = start(config(RiskConfig {
        reference_price: Some(10_000),
        ..RiskConfig::default()
    }))
    .await;
    let mut honest = srv.ws("/ws").await;
    let mut x = srv.ws("/ws").await;
    let mut y = srv.ws("/ws").await;
    let bid = rest_on(&mut honest, limit(1, "buy", 9_999, 1)).await;
    // Y's ask is first in the queue at X's level.
    rest_on(&mut y, limit(2, "sell", 10_500, 1)).await;
    rest_on(&mut x, limit(3, "sell", 10_500, 1)).await;
    // Y's buy cancels its own ask (cancel_oldest) and trades with X. The
    // engine reports the cancel before the trade and the level update after.
    y.send_json(json!({"type": "new_order", "client_order_id": 4, "side": "buy", "order_type": "limit", "price": 10_500, "qty": 1, "stp": "cancel_oldest"}))
        .await;
    let mut kinds = Vec::new();
    while kinds.last() != Some(&ReportKind::Fill) {
        kinds.push(report(&mut y).await.kind);
    }
    assert!(kinds.contains(&ReportKind::Cancelled), "{kinds:?}");
    assert_eq!(report(&mut x).await.kind, ReportKind::Fill);
    cancel(&mut honest, bid).await;

    // Only the two traders quoted asks: the anchor stays at 10,000.
    rejected(&mut honest, limit(5, "buy", 11_000, 1), Reason::PriceBand).await;
    rest_on(&mut honest, limit(6, "buy", 10_500, 1)).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_trade_falls_back_to_configured_reference() {
    for configured in [false, true] {
        let mut c = config(RiskConfig {
            reference_trade_ttl_s: 1,
            ..RiskConfig::default()
        });
        c.apply_risk_env(|key| {
            (configured && key == "TICKFORGE_RISK_REFERENCE_PRICE").then(|| "10000".to_owned())
        });
        let srv = start(c).await;
        let mut maker = srv.ws("/ws").await;
        let mut taker = srv.ws("/ws").await;
        let mut bidder = srv.ws("/ws").await;

        // A third account quotes both sides, so the trade qualifies.
        let bid = rest_on(&mut bidder, limit(1, "buy", 10_449, 1)).await;
        rest_on(&mut maker, limit(2, "sell", 10_450, 1)).await;
        let ask = rest_on(&mut bidder, limit(7, "sell", 10_500, 1)).await;
        taker.send_json(market(3, "buy", 1)).await;
        assert_eq!(report(&mut taker).await.kind, ReportKind::Ack);
        let fill = report(&mut taker).await;
        assert_eq!((fill.kind, fill.price), (ReportKind::Fill, Some(10_450)));
        assert_eq!(report(&mut maker).await.kind, ReportKind::Fill);
        cancel(&mut bidder, bid).await;
        cancel(&mut bidder, ask).await;
        // The gateway records the trade before it sends the fill reports.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        let far_ask = limit(4, "sell", 1_000_000, 1);
        if configured {
            rejected(&mut maker, far_ask, Reason::PriceBand).await;
        } else {
            rest_on(&mut maker, far_ask).await;
        }
        taker.send_json(market(5, "buy", 1)).await;
        assert_eq!(report(&mut taker).await.kind, ReportKind::Ack);
        let outcome = report(&mut taker).await;
        if configured {
            assert_eq!(
                (outcome.kind, outcome.reason),
                (ReportKind::Cancelled, Some(Reason::NoLiquidity))
            );
            // 11,000 is 550 ticks above the trade and 1,000 above the opening reference.
            rejected(&mut taker, limit(6, "buy", 11_000, 1), Reason::PriceBand).await;
        } else {
            assert_eq!(
                (outcome.kind, outcome.price),
                (ReportKind::Fill, Some(1_000_000))
            );
        }
        srv.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn position_limit_counts_fills_and_open_orders_and_resets_on_cancel() {
    let srv = start(config(RiskConfig {
        max_position: 10,
        ..RiskConfig::disabled()
    }))
    .await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;

    // Open buys count toward the long exposure.
    rest_on(&mut a, limit(1, "buy", 100, 6)).await;
    rejected(&mut a, limit(2, "buy", 99, 5), Reason::PositionLimit).await;
    let four = rest_on(&mut a, limit(3, "buy", 99, 4)).await;
    rejected(&mut a, market(4, "buy", 1), Reason::PositionLimit).await;
    // The short side is separate.
    let s = rest_on(&mut a, limit(5, "sell", 200, 10)).await;
    rejected(&mut a, limit(6, "sell", 201, 1), Reason::PositionLimit).await;
    cancel(&mut a, s).await;
    // Another account is not affected.
    let other = rest_on(&mut b, limit(7, "buy", 50, 10)).await;
    cancel(&mut b, other).await;

    // A cancel gives the room back.
    cancel(&mut a, four).await;
    let four = rest_on(&mut a, limit(8, "buy", 98, 4)).await;

    // Fills move open quantity into the position: B sells 6 into A's bid.
    b.send_json(market(9, "sell", 6)).await;
    assert_eq!(report(&mut b).await.kind, ReportKind::Ack);
    assert_eq!(report(&mut b).await.kind, ReportKind::Fill);
    let fill = report(&mut a).await;
    assert_eq!((fill.kind, fill.last_qty), (ReportKind::Fill, 6));
    // Long exposure: position 6 + open 4 = 10.
    rejected(&mut a, limit(10, "buy", 97, 1), Reason::PositionLimit).await;
    // Short exposure: -6 + 16 = 10 fits, 17 does not.
    rejected(&mut a, limit(11, "sell", 300, 17), Reason::PositionLimit).await;
    let short = rest_on(&mut a, limit(12, "sell", 300, 16)).await;
    cancel(&mut a, short).await;

    // At the limit, raising an order is refused; reducing it never is.
    rejected(
        &mut a,
        json!({"type": "amend", "order_id": four, "qty": 5}),
        Reason::PositionLimit,
    )
    .await;
    a.send_json(json!({"type": "amend", "order_id": four, "qty": 1}))
        .await;
    let amended = report(&mut a).await;
    assert_eq!((amended.kind, amended.leaves_qty), (ReportKind::Amended, 1));
    // Exposure is now 6 + 1: three more lots fit.
    rejected(&mut a, limit(13, "buy", 97, 4), Reason::PositionLimit).await;
    let three = rest_on(&mut a, limit(14, "buy", 97, 3)).await;

    // Selling the position flat frees the long side again.
    cancel(&mut a, four).await;
    cancel(&mut a, three).await;
    rest_on(&mut b, limit(15, "buy", 90, 6)).await;
    a.send_json(market(16, "sell", 6)).await;
    assert_eq!(report(&mut a).await.kind, ReportKind::Ack);
    let fill = report(&mut a).await;
    assert_eq!((fill.kind, fill.last_qty), (ReportKind::Fill, 6));
    rest_on(&mut a, limit(17, "buy", 96, 10)).await;
    rejected(&mut a, limit(18, "buy", 95, 1), Reason::PositionLimit).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_limits_leave_ordinary_and_sweep_sized_orders_alone() {
    let srv = start(config(RiskConfig {
        reference_price: Some(10_000),
        ..RiskConfig::default()
    }))
    .await;
    let mut maker = srv.ws("/ws").await;
    let mut whale = srv.ws("/ws").await;
    // A deep ladder like the demo makers', then a five-level sweep.
    let mut total = 0;
    for (i, step) in (0..6i64).enumerate() {
        let qty = 80 + 10 * step;
        rest_on(
            &mut maker,
            limit(i as u64 + 1, "sell", 10_000 + 2 * step, qty),
        )
        .await;
        total += qty;
    }
    rest_on(&mut maker, limit(99, "buy", 9_990, 50)).await;
    whale.send_json(market(1, "buy", total - 130)).await;
    assert_eq!(report(&mut whale).await.kind, ReportKind::Ack);
    let mut filled = 0;
    while filled < total - 130 {
        filled += report(&mut whale).await.last_qty;
    }
    let s = stats(&srv).await;
    for reason in Reason::RISK {
        assert_eq!(s.rejects[reason.as_str()], 0, "{reason:?}");
    }
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_trade_prevention_is_chosen_per_order_with_a_config_default() {
    let srv = start(GatewayConfig {
        default_stp: StpMode::CancelNewest,
        ..GatewayConfig::default()
    })
    .await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;

    // Default (cancel_newest): A's crossing buy is cancelled, its sell stays.
    let resting = rest_on(&mut a, limit(1, "sell", 100, 5)).await;
    a.send_json(limit(2, "buy", 100, 3)).await;
    let ack = report(&mut a).await;
    assert_eq!(ack.kind, ReportKind::Ack);
    let c = report(&mut a).await;
    assert_eq!(
        (c.kind, c.reason, c.order_id),
        (ReportKind::Cancelled, Some(Reason::SelfTrade), ack.order_id)
    );

    // Another account trades normally against it.
    b.send_json(limit(3, "buy", 100, 1)).await;
    assert_eq!(report(&mut b).await.kind, ReportKind::Ack);
    assert_eq!(report(&mut b).await.kind, ReportKind::Fill);
    assert_eq!(report(&mut a).await.kind, ReportKind::PartialFill);

    // Explicit `none`: A trades with itself.
    a.send_json(json!({"type": "new_order", "client_order_id": 4, "side": "buy", "order_type": "limit", "price": 100, "qty": 1, "stp": "none"}))
        .await;
    let mut kinds = Vec::new();
    for _ in 0..3 {
        let r = report(&mut a).await;
        kinds.push((r.kind, r.order_id == Some(resting)));
    }
    assert!(kinds.contains(&(ReportKind::Fill, false)), "{kinds:?}");
    assert!(
        kinds.contains(&(ReportKind::PartialFill, true)),
        "{kinds:?}"
    );

    // cancel_oldest over the binary socket (no bids left in the book): the
    // resting buy goes, the sell rests.
    let mut bin = srv.ws("/ws/bin").await;
    let buy = NewOrderReq {
        client_order_id: 5,
        side: Side::Buy,
        order_type: OrderType::Limit,
        price: Some(95),
        qty: 2,
    };
    bin.send_binary(postcard::to_allocvec(&BinClientMsg::NewOrder(buy)).unwrap())
        .await;
    let ack = bin_report(&mut bin).await;
    assert_eq!(ack.kind, ReportKind::Ack);
    let sell = NewOrderReq {
        client_order_id: 6,
        side: Side::Sell,
        order_type: OrderType::Limit,
        price: Some(95),
        qty: 1,
    };
    let msg = BinClientMsg::NewOrderStp(sell, StpMode::CancelOldest);
    bin.send_binary(postcard::to_allocvec(&msg).unwrap()).await;
    let mut seen = Vec::new();
    for _ in 0..2 {
        let r = bin_report(&mut bin).await;
        seen.push((r.kind, r.reason, r.client_order_id));
    }
    assert!(
        seen.contains(&(ReportKind::Cancelled, Some(Reason::SelfTrade), 5)),
        "{seen:?}"
    );
    assert!(seen.contains(&(ReportKind::Ack, None, 6)), "{seen:?}");

    // REST takes the field too.
    let (status, body) = srv
        .rest(
            "POST",
            "/orders",
            Some(json!({"client_order_id": 7, "side": "sell", "order_type": "limit", "price": 120, "qty": 1, "stp": "cancel_both"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = srv
        .rest(
            "POST",
            "/orders",
            Some(json!({"client_order_id": 8, "side": "buy", "order_type": "limit", "price": 120, "qty": 1, "stp": "sideways"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    srv.stop().await;
}

async fn bin_report(ws: &mut Ws) -> ExecReport {
    match ws.next_frame(common::TIMEOUT).await {
        Some(Message::Binary(b)) => match postcard::from_bytes::<BinServerMsg>(&b).unwrap() {
            BinServerMsg::ExecReport(r) => r,
            other => panic!("expected exec report, got {other:?}"),
        },
        other => panic!("expected binary frame, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn position_limit_holds_under_pipelined_concurrent_flow() {
    let srv = start(config(RiskConfig {
        max_position: 10,
        ..RiskConfig::disabled()
    }))
    .await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;
    const N: u64 = 200;
    // A only buys, so its long exposure (position + open buys) can only grow
    // through fills it was allowed to rest for: at most 10 lots ever fill.
    let buys = async {
        for cid in 1..=N {
            a.send_json(limit(cid, "buy", 100, 1)).await;
        }
    };
    let sells = async {
        for cid in 1..=N {
            b.send_json(market(cid, "sell", 1)).await;
        }
    };
    tokio::join!(buys, sells);
    let (mut acks, mut rejects, mut bought) = (0u64, 0u64, 0i64);
    while acks + rejects < N {
        let r = report(&mut a).await;
        match r.kind {
            ReportKind::Ack => acks += 1,
            ReportKind::Rejected => {
                assert_eq!(r.reason, Some(Reason::PositionLimit), "{r:?}");
                rejects += 1;
            }
            ReportKind::Fill | ReportKind::PartialFill => bought += r.last_qty,
            other => panic!("unexpected {other:?}"),
        }
    }
    // Remaining fills for acked orders.
    while let Some(ServerMsg::ExecReport(r)) =
        a.try_recv(std::time::Duration::from_millis(300)).await
    {
        if matches!(r.kind, ReportKind::Fill | ReportKind::PartialFill) {
            bought += r.last_qty;
        }
    }
    assert!(acks <= 10, "acked {acks}");
    assert!(bought <= 10, "bought {bought}");
    assert!(rejects >= N - 10, "rejected {rejects}");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_oldest_reports_to_the_maker_owner_and_releases_its_exposure() {
    let srv = start(GatewayConfig {
        risk: RiskConfig {
            max_position: 10,
            ..RiskConfig::disabled()
        },
        ..GatewayConfig::default()
    })
    .await;
    let mut a = srv.ws("/ws").await;
    let mut other = srv.ws("/ws").await;
    let maker = rest_on(&mut a, limit(1, "sell", 100, 10)).await;
    // Short exposure is full.
    rejected(&mut a, limit(2, "sell", 101, 1), Reason::PositionLimit).await;
    a.send_json(json!({"type": "new_order", "client_order_id": 3, "side": "buy", "order_type": "limit", "price": 100, "qty": 4, "stp": "cancel_oldest"}))
        .await;
    let mut seen = Vec::new();
    for _ in 0..2 {
        let r = report(&mut a).await;
        seen.push((r.kind, r.reason, r.order_id == Some(maker), r.leaves_qty));
    }
    assert!(
        seen.contains(&(ReportKind::Cancelled, Some(Reason::SelfTrade), true, 0)),
        "{seen:?}"
    );
    assert!(seen.iter().any(|s| s.0 == ReportKind::Ack), "{seen:?}");
    // The other socket saw nothing about it.
    assert!(other
        .try_recv(std::time::Duration::from_millis(200))
        .await
        .is_none());
    // The maker's 10 lots no longer count: short side is free again.
    rest_on(&mut a, limit(4, "sell", 120, 10)).await;
    srv.stop().await;
}

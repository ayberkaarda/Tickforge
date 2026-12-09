//! Adversarial clients against the pre-trade risk layer on a live gateway:
//! limit multiplication across owners, reference-price manipulation,
//! exposure release on every self-trade path and pipelined amend races.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{start, Ws};
use gateway::protocol::{ExecReport, Reason, ReportKind, ServerMsg};
use gateway::{GatewayConfig, RiskConfig};
use serde_json::{json, Value};

fn config(risk: RiskConfig) -> GatewayConfig {
    GatewayConfig {
        risk,
        ..GatewayConfig::default()
    }
}

fn position_only(max: i64) -> GatewayConfig {
    config(RiskConfig {
        max_position: max,
        ..RiskConfig::disabled()
    })
}

async fn report(ws: &mut Ws) -> ExecReport {
    match ws.recv().await {
        ServerMsg::ExecReport(r) => r,
        other => panic!("expected exec report, got {other:?}"),
    }
}

/// Every report until the socket stays quiet for `quiet`.
async fn drain(ws: &mut Ws, quiet: Duration) -> Vec<ExecReport> {
    let mut out = Vec::new();
    while let Some(msg) = ws.try_recv(quiet).await {
        if let ServerMsg::ExecReport(r) = msg {
            out.push(r);
        }
    }
    out
}

fn limit(cid: u64, side: &str, price: i64, qty: i64) -> Value {
    json!({"type": "new_order", "client_order_id": cid, "side": side, "order_type": "limit", "price": price, "qty": qty})
}

fn limit_stp(cid: u64, side: &str, price: i64, qty: i64, stp: &str) -> Value {
    let mut v = limit(cid, side, price, qty);
    v["stp"] = stp.into();
    v
}

async fn ack(ws: &mut Ws, msg: Value) -> u64 {
    ws.send_json(msg).await;
    let r = report(ws).await;
    assert_eq!(r.kind, ReportKind::Ack, "{r:?}");
    r.order_id.unwrap()
}

async fn reject(ws: &mut Ws, msg: Value, reason: Reason) {
    ws.send_json(msg).await;
    let r = report(ws).await;
    assert_eq!(
        (r.kind, r.reason),
        (ReportKind::Rejected, Some(reason)),
        "{r:?}"
    );
}

/// One account wash-trades 1 lot with itself at `price`, self-trade
/// prevention explicitly off (both orders acked, both filled).
async fn wash(ws: &mut Ws, cid: u64, price: i64) {
    ws.send_json(limit_stp(cid, "sell", price, 1, "none")).await;
    ws.send_json(limit_stp(cid + 1, "buy", price, 1, "none"))
        .await;
    let got = drain(ws, Duration::from_millis(300)).await;
    let fills = got.iter().filter(|r| r.kind == ReportKind::Fill).count();
    assert_eq!(fills, 2, "wash at {price}: {got:?}");
}

// --------------------------------------------------------------------------
// Accounts: limits are per account, not per connection, and survive reconnects.

async fn new_account(srv: &common::TestServer) -> String {
    let (status, body) = common::rest(&srv.router, "POST", "/accounts", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["idle_timeout_s"], 1800);
    body["account_key"].as_str().unwrap().to_owned()
}

async fn bound_session(srv: &common::TestServer, key: &str) -> (StatusCode, Value) {
    common::rest(
        &srv.router,
        "POST",
        "/session",
        Some(json!({ "account_key": key })),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_account_shares_its_limit_across_sockets_and_rest_sessions() {
    let srv = start(position_only(10)).await;
    let key = new_account(&srv).await;
    let mut w1 = srv.ws(&format!("/ws?account_key={key}")).await;
    let mut w2 = srv.ws(&format!("/ws/bin?account_key={key}")).await;
    let mut w3 = srv.ws(&format!("/ws?account_key={key}")).await;
    ack(&mut w1, limit(1, "buy", 100, 6)).await;
    ack(&mut w3, limit(1, "buy", 99, 4)).await;
    reject(&mut w3, limit(2, "buy", 98, 1), Reason::PositionLimit).await;
    let _ = w2.stream.close(None).await;

    let (status, body) = bound_session(&srv, &key).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().unwrap().to_owned();
    let (status, body) = srv
        .rest_as(
            &token,
            "POST",
            "/orders",
            Some(json!({"client_order_id": 3, "side": "buy", "order_type": "limit", "price": 97, "qty": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reports"][0]["reason"], "position_limit");

    // Unknown keys are refused, for sockets and REST sessions alike.
    let url = format!("ws://{}/ws?account_key=nope", srv.addr);
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
    let (status, _) = bound_session(&srv, "nope").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The book holds 10, not one limit per connection.
    let (book, _) = srv.server_book();
    assert_eq!(book.bids.values().sum::<i64>(), 10);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unbound_sessions_and_new_accounts_are_capped_per_ip() {
    let srv = start(GatewayConfig {
        max_accounts_per_ip: 3,
        max_rest_sessions_per_ip: 2,
        ..position_only(10)
    })
    .await;
    // Three sockets from 127.0.0.1, one ephemeral account each.
    let mut conns = Vec::new();
    for _ in 0..3 {
        conns.push(srv.ws("/ws").await);
    }
    let url = format!("ws://{}/ws", srv.addr);
    assert!(
        tokio_tungstenite::connect_async(url.clone()).await.is_err(),
        "a fourth account from the same address"
    );
    drop(conns.pop());
    let mut ok = false;
    for _ in 0..50 {
        if tokio_tungstenite::connect_async(url.clone()).await.is_ok() {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ok, "a closed socket frees its account slot");

    // In-process REST requests share one address: the harness's own token
    // already holds one account; one named account, then the cap.
    new_account(&srv).await;
    let mut taken = 2;
    while taken < 3 {
        let (status, _) = common::rest(&srv.router, "POST", "/session", None).await;
        assert_eq!(status, StatusCode::CREATED);
        taken += 1;
    }
    let (status, body) = common::rest(&srv.router, "POST", "/accounts", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "account_limit");
    // REST sessions per address are capped too.
    let key_srv = start(GatewayConfig {
        max_rest_sessions_per_ip: 1,
        ..GatewayConfig::default()
    })
    .await;
    let (status, body) = common::rest(&key_srv.router, "POST", "/session", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "connection_limit");
    key_srv.stop().await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnecting_keeps_the_account_position() {
    let srv = start(position_only(10)).await;
    let mut m1 = srv.ws("/ws").await;
    ack(&mut m1, limit(1, "sell", 100, 10)).await;
    let mut m2 = srv.ws("/ws").await;
    ack(&mut m2, limit(1, "sell", 100, 10)).await;

    let key = new_account(&srv).await;
    let path = format!("/ws?account_key={key}");
    let mut a = srv.ws(&path).await;
    a.send_json(limit(2, "buy", 100, 10)).await;
    let got = drain(&mut a, Duration::from_millis(300)).await;
    assert!(got.iter().any(|r| r.kind == ReportKind::Fill), "{got:?}");
    reject(&mut a, limit(3, "buy", 100, 1), Reason::PositionLimit).await;
    drop(a);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Same account, new socket: still long 10.
    let mut a2 = srv.ws(&path).await;
    reject(&mut a2, limit(4, "buy", 100, 1), Reason::PositionLimit).await;
    // Selling down is room on the short side (-10 + 20 = 10).
    ack(&mut a2, limit(5, "sell", 200, 20)).await;
    let (book, _) = srv.server_book();
    assert_eq!(book.asks.get(&100), Some(&10));
    srv.stop().await;
}

// --------------------------------------------------------------------------
// Price band reference: the mid, else the last trade between two accounts.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_trades_never_set_the_band_reference() {
    let srv = start(GatewayConfig::default()).await;
    let mut attacker = srv.ws("/ws").await;
    // Default STP (cancel_newest): the wash does not even print.
    attacker.send_json(limit(1, "sell", 1, 1)).await;
    attacker.send_json(limit(2, "buy", 1, 1)).await;
    let got = drain(&mut attacker, Duration::from_millis(300)).await;
    assert!(got.iter().all(|r| r.kind != ReportKind::Fill), "{got:?}");
    assert!(
        got.iter().any(|r| r.reason == Some(Reason::SelfTrade)),
        "{got:?}"
    );
    // With STP explicitly off it prints, but moves no reference.
    let (book, _) = srv.server_book();
    assert!(book.bids.is_empty());
    wash(&mut attacker, 3, 1).await;
    let mut victim = srv.ws("/ws").await;
    ack(&mut victim, limit(10, "buy", 10_000, 1)).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_trades_do_not_walk_the_band_and_sockets_of_one_account_cannot_wash() {
    let srv = start(GatewayConfig::default()).await;
    let mut a = srv.ws("/ws").await;
    let mut px = 10_000;
    for round in 0..4 {
        px = px * 105 / 100;
        wash(&mut a, 10 + 2 * round, px).await;
    }
    // No cross-account trade, empty book: still no reference, no band.
    let mut other = srv.ws("/ws").await;
    let far = ack(&mut other, limit(1, "buy", 1, 1)).await;
    other
        .send_json(json!({"type": "cancel", "order_id": far}))
        .await;
    drain(&mut other, Duration::from_millis(100)).await;

    // Two sockets bound to one account: STP sees them as the same account.
    let (status, body) = common::rest(&srv.router, "POST", "/accounts", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let key = body["account_key"].as_str().unwrap();
    let mut s1 = srv.ws(&format!("/ws?account_key={key}")).await;
    let mut s2 = srv.ws(&format!("/ws?account_key={key}")).await;
    ack(&mut s1, limit_stp(100, "sell", 20_000, 1, "cancel_both")).await;
    s2.send_json(limit_stp(200, "buy", 20_000, 1, "cancel_both"))
        .await;
    let got = drain(&mut s2, Duration::from_millis(300)).await;
    assert!(got.iter().all(|r| r.kind != ReportKind::Fill), "{got:?}");
    assert!(
        got.iter().any(|r| r.reason == Some(Reason::SelfTrade)),
        "{got:?}"
    );
    let got = drain(&mut s1, Duration::from_millis(100)).await;
    assert!(
        got.iter().any(|r| r.reason == Some(Reason::SelfTrade)),
        "the resting order's owner hears of its cancel: {got:?}"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_width_band_is_refused_at_startup() {
    let bad = config(RiskConfig {
        price_band_bps: 500,
        price_band_ticks: 0,
        ..RiskConfig::disabled()
    });
    let err = gateway::Gateway::start(bad).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("price_band_ticks"), "{err}");
    // Ticks-only and fully disabled bands are fine.
    for risk in [
        RiskConfig {
            price_band_ticks: 1,
            ..RiskConfig::disabled()
        },
        RiskConfig::disabled(),
    ] {
        let srv = start(config(risk)).await;
        srv.stop().await;
    }
}

// --------------------------------------------------------------------------
// Exposure is released on every path an order can leave by.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exposure_is_released_on_every_self_trade_path() {
    let srv = start(position_only(10)).await;
    let mut a = srv.ws("/ws").await;

    // CancelBoth: resting buy 10 and incoming sell 10 both cancelled.
    ack(&mut a, limit(1, "buy", 100, 10)).await;
    a.send_json(limit_stp(2, "sell", 100, 10, "cancel_both"))
        .await;
    let got = drain(&mut a, Duration::from_millis(300)).await;
    let stp = got
        .iter()
        .filter(|r| r.reason == Some(Reason::SelfTrade))
        .count();
    assert_eq!(stp, 2, "{got:?}");
    let b = ack(&mut a, limit(3, "buy", 90, 10)).await;
    let s = ack(&mut a, limit(4, "sell", 200, 10)).await;
    for id in [b, s] {
        a.send_json(json!({"type": "cancel", "order_id": id})).await;
    }
    drain(&mut a, Duration::from_millis(300)).await;

    // CancelNewest stored on a resting buy, amended across own ask: Amended
    // then SelfTrade cancel of the amended order.
    let bid = ack(&mut a, limit_stp(5, "buy", 90, 5, "cancel_newest")).await;
    ack(&mut a, limit(6, "sell", 100, 5)).await;
    a.send_json(json!({"type": "amend", "order_id": bid, "price": 100, "qty": 5}))
        .await;
    let got = drain(&mut a, Duration::from_millis(300)).await;
    assert!(
        got.iter()
            .any(|r| r.order_id == Some(bid) && r.reason == Some(Reason::SelfTrade)),
        "{got:?}"
    );
    // Buy side is empty again (the amend's hold is gone too); sell side holds 5.
    ack(&mut a, limit(7, "buy", 50, 10)).await;
    reject(&mut a, limit(8, "sell", 300, 6), Reason::PositionLimit).await;
    ack(&mut a, limit(9, "sell", 300, 5)).await;

    srv.stop().await;

    // Market order with nothing to hit: the NoLiquidity cancel releases it.
    let srv = start(position_only(10)).await;
    let mut c = srv.ws("/ws").await;
    c.send_json(json!({"type": "new_order", "client_order_id": 1, "side": "sell", "order_type": "market", "qty": 10}))
        .await;
    let got = drain(&mut c, Duration::from_millis(300)).await;
    assert!(
        got.iter().any(|r| r.reason == Some(Reason::NoLiquidity)),
        "{got:?}"
    );
    ack(&mut c, limit(2, "sell", 100, 10)).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_rejected_and_stale_amends_release_their_hold() {
    let srv = start(position_only(10)).await;
    let mut maker = srv.ws("/ws").await;
    let mut a = srv.ws("/ws").await;
    let id = ack(&mut a, limit(1, "buy", 100, 1)).await;
    // The maker's fill and a's amend (to 10) come from two sockets, so either
    // may reach the bridge first:
    // - fill first: the amend is rejected (by the engine if the bridge sent it
    //   before seeing the fill, locally otherwise) and must release its hold;
    // - amend first: it applies (open 10), then the fill takes 1, leaving 9
    //   resting, which the test cancels.
    maker.send_json(limit(1, "sell", 100, 1)).await;
    a.send_json(json!({"type": "amend", "order_id": id, "qty": 10}))
        .await;
    // Wait for both outcomes on a's socket: its fill and the amend's answer.
    let (mut filled, mut amended, mut refused) = (false, false, false);
    let mut seen = Vec::new();
    while !(filled && (amended || refused)) {
        let r = report(&mut a).await;
        assert_eq!(r.order_id, Some(id), "{seen:?} then {r:?}");
        match r.kind {
            ReportKind::Fill | ReportKind::PartialFill => filled = true,
            ReportKind::Amended => amended = true,
            ReportKind::Rejected => refused = true,
            _ => panic!("{seen:?} then {r:?}"),
        }
        seen.push(r);
    }
    if amended {
        a.send_json(json!({"type": "cancel", "order_id": id})).await;
        let r = report(&mut a).await;
        assert_eq!(r.kind, ReportKind::Cancelled, "{seen:?} then {r:?}");
    }
    // Long 1, nothing open and nothing held: exactly 9 more lots fit.
    ack(&mut a, limit(2, "buy", 50, 9)).await;
    reject(&mut a, limit(3, "buy", 50, 1), Reason::PositionLimit).await;
    srv.stop().await;
}

// --------------------------------------------------------------------------
// Pipelined amends and crossing orders against deep liquidity.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipelined_amends_and_crossing_orders_never_exceed_the_position_limit() {
    for round in 0..5 {
        let srv = start(position_only(10)).await;
        let mut makers = Vec::new();
        for _ in 0..6 {
            let mut m = srv.ws("/ws").await;
            ack(&mut m, limit(1, "sell", 100, 10)).await;
            makers.push(m);
        }
        let mut a = srv.ws("/ws").await;
        let mut ids = Vec::new();
        for i in 0..5 {
            ids.push(ack(&mut a, limit(10 + i, "buy", 99, 1)).await);
        }
        // Burst without waiting: amends across the book up to the limit and
        // new crossing orders, interleaved.
        for (n, &id) in ids.iter().enumerate() {
            a.send_json(json!({"type": "amend", "order_id": id, "price": 100, "qty": 10}))
                .await;
            a.send_json(limit(100 + n as u64, "buy", 100, 6)).await;
            a.send_json(json!({"type": "amend", "order_id": id, "price": 100, "qty": 6}))
                .await;
        }
        let got = drain(&mut a, Duration::from_millis(500)).await;
        let filled: i64 = got
            .iter()
            .filter(|r| matches!(r.kind, ReportKind::Fill | ReportKind::PartialFill))
            .map(|r| r.last_qty)
            .sum();
        let (book, _) = srv.server_book();
        let sold = 60 - book.asks.get(&100).copied().unwrap_or(0);
        assert_eq!(filled, sold, "round {round}: {got:?}");
        assert!(
            filled + book.bids.values().sum::<i64>() <= 10,
            "round {round}: long {filled} + resting {:?} over the limit",
            book.bids
        );
        srv.stop().await;
    }
}

//! Order entry over WebSocket (JSON and binary) and REST.

mod common;

use axum::http::StatusCode;
use common::{start, Ws};
use engine::Side;
use gateway::protocol::{
    BinClientMsg, BinServerMsg, ExecReport, NewOrderReq, OrderResponse, OrderType, Reason,
    ReportKind, ServerMsg,
};
use gateway::GatewayConfig;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

async fn report(ws: &mut Ws) -> ExecReport {
    match ws.recv().await {
        ServerMsg::ExecReport(r) => r,
        other => panic!("expected exec report, got {other:?}"),
    }
}

fn limit(cid: u64, side: &str, price: i64, qty: i64) -> serde_json::Value {
    json!({"type": "new_order", "client_order_id": cid, "side": side, "order_type": "limit", "price": price, "qty": qty})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_order_gets_ack_then_fill_and_counterparty_gets_its_fill() {
    let srv = start(GatewayConfig::default()).await;
    let mut maker = srv.ws("/ws").await;
    let mut taker = srv.ws("/ws").await;

    maker.send_json(limit(1, "sell", 100, 10)).await;
    let ack = report(&mut maker).await;
    assert_eq!(ack.kind, ReportKind::Ack);
    assert_eq!(ack.client_order_id, 1);
    assert_eq!(ack.leaves_qty, 10);
    let maker_id = ack.order_id.unwrap();

    taker.send_json(limit(7, "buy", 100, 4)).await;
    let ack = report(&mut taker).await;
    assert_eq!((ack.kind, ack.client_order_id), (ReportKind::Ack, 7));
    let fill = report(&mut taker).await;
    assert_eq!(fill.kind, ReportKind::Fill);
    assert_eq!(
        (fill.price, fill.last_qty, fill.leaves_qty),
        (Some(100), 4, 0)
    );
    assert_eq!(fill.order_id, ack.order_id);
    assert!(fill.engine_seq > 0);

    let partial = report(&mut maker).await;
    assert_eq!(partial.kind, ReportKind::PartialFill);
    assert_eq!(partial.order_id, Some(maker_id));
    assert_eq!((partial.last_qty, partial.leaves_qty), (4, 6));

    // Only the owner may cancel or amend.
    taker
        .send_json(json!({"type": "cancel", "order_id": maker_id}))
        .await;
    let rej = report(&mut taker).await;
    assert_eq!(
        (rej.kind, rej.reason),
        (ReportKind::Rejected, Some(Reason::UnknownOrder))
    );

    maker
        .send_json(json!({"type": "amend", "order_id": maker_id, "price": 101, "qty": 5}))
        .await;
    let amended = report(&mut maker).await;
    assert_eq!(amended.kind, ReportKind::Amended);
    assert_eq!((amended.price, amended.leaves_qty), (Some(101), 5));

    // A market buy sweeps the rest: both sides fully filled.
    taker
        .send_json(json!({"type": "new_order", "client_order_id": 8, "side": "buy", "order_type": "market", "qty": 5}))
        .await;
    assert_eq!(report(&mut taker).await.kind, ReportKind::Ack);
    let fill = report(&mut taker).await;
    assert_eq!(
        (fill.kind, fill.price, fill.last_qty),
        (ReportKind::Fill, Some(101), 5)
    );
    let fill = report(&mut maker).await;
    assert_eq!((fill.kind, fill.leaves_qty), (ReportKind::Fill, 0));

    // Resting order, then a user cancel.
    maker.send_json(limit(2, "buy", 90, 3)).await;
    let id = report(&mut maker).await.order_id.unwrap();
    maker
        .send_json(json!({"type": "cancel", "order_id": id}))
        .await;
    let c = report(&mut maker).await;
    assert_eq!(
        (c.kind, c.reason, c.client_order_id),
        (ReportKind::Cancelled, Some(Reason::UserRequested), 2)
    );
    srv.stop().await;
}

async fn bin_send(ws: &mut Ws, msg: BinClientMsg) {
    ws.send_binary(postcard::to_allocvec(&msg).unwrap()).await;
}

async fn bin_recv(ws: &mut Ws) -> BinServerMsg {
    match ws.next_frame(common::TIMEOUT).await {
        Some(Message::Binary(b)) => postcard::from_bytes(&b).unwrap(),
        other => panic!("expected binary frame, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_order_entry_round_trips() {
    let srv = start(GatewayConfig::default()).await;
    let mut a = srv.ws("/ws/bin").await;
    let mut b = srv.ws("/ws/bin").await;
    let new = |cid, side, qty| {
        BinClientMsg::NewOrder(NewOrderReq {
            client_order_id: cid,
            side,
            order_type: OrderType::Limit,
            price: Some(250),
            qty,
        })
    };
    bin_send(&mut a, new(1, Side::Buy, 3)).await;
    let BinServerMsg::ExecReport(ack) = bin_recv(&mut a).await else {
        panic!()
    };
    assert_eq!(ack.kind, ReportKind::Ack);
    bin_send(&mut b, new(2, Side::Sell, 3)).await;
    let BinServerMsg::ExecReport(ack) = bin_recv(&mut b).await else {
        panic!()
    };
    assert_eq!(ack.kind, ReportKind::Ack);
    let BinServerMsg::ExecReport(fill) = bin_recv(&mut b).await else {
        panic!()
    };
    assert_eq!((fill.kind, fill.last_qty), (ReportKind::Fill, 3));
    let BinServerMsg::ExecReport(fill) = bin_recv(&mut a).await else {
        panic!()
    };
    assert_eq!((fill.kind, fill.price), (ReportKind::Fill, Some(250)));
    bin_send(&mut a, BinClientMsg::Ping).await;
    assert_eq!(bin_recv(&mut a).await, BinServerMsg::Pong);
    srv.stop().await;
}

fn reports(v: serde_json::Value) -> Vec<ExecReport> {
    serde_json::from_value::<OrderResponse>(v).unwrap().reports
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_order_entry_and_book_snapshot() {
    let srv = start(GatewayConfig {
        // One owner trades with itself here; self-trade prevention is off.
        default_stp: gateway::protocol::StpMode::None,
        ..GatewayConfig::default()
    })
    .await;
    let order = |cid, side: &str, price: i64, qty: i64| json!({"client_order_id": cid, "side": side, "order_type": "limit", "price": price, "qty": qty});

    let (status, body) = srv
        .rest("POST", "/orders", Some(order(1, "sell", 101, 5)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let r = reports(body);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].kind, ReportKind::Ack);
    let ask_id = r[0].order_id.unwrap();

    srv.rest("POST", "/orders", Some(order(2, "sell", 102, 7)))
        .await;
    srv.rest("POST", "/orders", Some(order(3, "buy", 99, 4)))
        .await;

    // Crossing buy: ack then fill in the same response.
    let (status, body) = srv
        .rest(
            "POST",
            "/orders",
            Some(json!({"client_order_id": 4, "side": "buy", "order_type": "market", "qty": 2})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let kinds: Vec<_> = reports(body).iter().map(|r| r.kind).collect();
    assert_eq!(kinds, vec![ReportKind::Ack, ReportKind::Fill]);

    let (status, book) = srv.rest("GET", "/book?depth=5", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(book["bids"], json!([{"price": 99, "qty": 4}]));
    assert_eq!(
        book["asks"],
        json!([{"price": 101, "qty": 3}, {"price": 102, "qty": 7}])
    );
    assert!(book["seq"].as_u64().unwrap() >= 5);
    let (_, top) = srv.rest("GET", "/book?depth=1", None).await;
    assert_eq!(top["asks"].as_array().unwrap().len(), 1);

    let (status, body) = srv
        .rest(
            "PATCH",
            &format!("/orders/{ask_id}"),
            Some(json!({"qty": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let r = reports(body);
    assert_eq!((r[0].kind, r[0].leaves_qty), (ReportKind::Amended, 1));

    let (status, body) = srv.rest("DELETE", &format!("/orders/{ask_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reports(body)[0].kind, ReportKind::Cancelled);
    let (status, _) = srv.rest("DELETE", &format!("/orders/{ask_id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, bad) = srv
        .rest("POST", "/orders", Some(order(9, "buy", 100, 0)))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reports(bad)[0].reason, Some(Reason::InvalidQty));

    let (_, book) = srv.rest("GET", "/book", None).await;
    assert_eq!(book["asks"], json!([{"price": 102, "qty": 7}]));

    let (status, stats) = srv.rest("GET", "/stats", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(stats["commands_total"].as_u64().unwrap() >= 6, "{stats}");
    assert!(stats["latency"]["count"].as_u64().unwrap() >= 6, "{stats}");
    let p50 = stats["latency"]["p50_us"].as_f64().unwrap();
    let max = stats["latency"]["max_us"].as_f64().unwrap();
    assert!(p50 > 0.0 && p50 <= max, "{stats}");
    assert!(stats["orders_per_sec"].is_number());
    // The rolling window is reported next to the cumulative figures; the
    // first window has not completed yet.
    assert_eq!(stats["latency_window_s"], json!(10), "{stats}");
    assert!(
        stats["latency_window"]["count"].as_u64().is_some(),
        "{stats}"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latency_lab_reports_buckets_ladder_and_rings() {
    let srv = start(GatewayConfig::default()).await;
    for cid in 1..=20 {
        let (status, _) = srv
            .rest(
                "POST",
                "/orders",
                Some(json!({"client_order_id": cid, "side": "buy", "order_type": "limit", "price": 100 + cid, "qty": 1})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    // A reply can reach the client before the bridge records its latency
    // sample (samples are flushed once per bridge pass), so wait briefly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let lab = loop {
        let (status, lab) = srv.rest("GET", "/latency", None).await;
        assert_eq!(status, StatusCode::OK);
        if lab["cumulative"]["count"] == 20 || std::time::Instant::now() > deadline {
            break lab;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert_eq!(lab["buckets_per_octave"], 5);
    let cumulative = &lab["cumulative"];
    assert_eq!(cumulative["count"], 20);
    let in_buckets: u64 = cumulative["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["count"].as_u64().unwrap())
        .sum();
    assert_eq!(in_buckets, 20);
    assert_eq!(cumulative["ladder"].as_array().unwrap().len(), 6);
    assert!(lab["rings"]["inbound"]["capacity"].as_u64().unwrap() >= 1024);
    assert!(lab["rings"]["inbound"]["high_water"].as_u64().unwrap() >= 1);
    assert!(lab["series"].is_array());
    srv.stop().await;
}

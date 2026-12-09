//! Malformed, oversized and abusive input is rejected without killing the
//! connection or the server; caps and graceful shutdown hold.

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use common::{start, Ws};
use futures_util::{SinkExt, StreamExt};
use gateway::protocol::{BinServerMsg, ErrorCode, Reason, ReportKind, ServerMsg};
use gateway::GatewayConfig;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

async fn expect_error(ws: &mut Ws, code: ErrorCode) {
    match ws.recv().await {
        ServerMsg::Error(e) => assert_eq!(e.code, code, "{e:?}"),
        other => panic!("expected {code:?} error, got {other:?}"),
    }
}

async fn expect_pong(ws: &mut Ws) {
    ws.send_json(json!({"type": "ping"})).await;
    assert_eq!(ws.recv().await, ServerMsg::Pong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_and_oversized_messages_are_rejected_and_the_socket_survives() {
    let config = GatewayConfig::default();
    let limit = config.max_message_bytes;
    let srv = start(config).await;
    let mut ws = srv.ws("/ws").await;

    ws.send_text("{not json".into()).await;
    expect_error(&mut ws, ErrorCode::Malformed).await;
    ws.send_json(json!({"type": "launch_rockets"})).await;
    expect_error(&mut ws, ErrorCode::Malformed).await;
    ws.send_json(json!({"type": "new_order", "side": "up", "qty": "many"}))
        .await;
    expect_error(&mut ws, ErrorCode::Malformed).await;
    ws.send_text("x".repeat(limit + 1)).await;
    expect_error(&mut ws, ErrorCode::TooLarge).await;
    ws.send_text(format!(
        "{{\"type\":\"ping\",\"pad\":\"{}\"}}",
        "y".repeat(2 * limit)
    ))
    .await;
    expect_error(&mut ws, ErrorCode::TooLarge).await;
    ws.send_binary(vec![0xff, 0x00, 0x13]).await;
    expect_error(&mut ws, ErrorCode::Unsupported).await;

    // Invalid orders get a rejected exec report, not an error.
    ws.send_json(json!({"type": "new_order", "client_order_id": 5, "side": "buy", "order_type": "limit", "price": 100, "qty": 0}))
        .await;
    match ws.recv().await {
        ServerMsg::ExecReport(r) => {
            assert_eq!(
                (r.kind, r.reason, r.client_order_id),
                (ReportKind::Rejected, Some(Reason::InvalidQty), 5)
            );
        }
        other => panic!("{other:?}"),
    }
    ws.send_json(json!({"type": "new_order", "client_order_id": 6, "side": "buy", "order_type": "limit", "qty": 1}))
        .await;
    assert!(
        matches!(ws.recv().await, ServerMsg::ExecReport(r) if r.reason == Some(Reason::MissingPrice))
    );

    // Still alive: ping and a real order work.
    expect_pong(&mut ws).await;
    ws.send_json(json!({"type": "new_order", "client_order_id": 7, "side": "buy", "order_type": "limit", "price": 100, "qty": 1}))
        .await;
    assert!(matches!(ws.recv().await, ServerMsg::ExecReport(r) if r.kind == ReportKind::Ack));

    // Binary endpoint: garbage and text frames are errors, then it still works.
    let mut bin = srv.ws("/ws/bin").await;
    bin.send_binary(vec![0xff; 9]).await;
    let garbage = bin.next_frame(common::TIMEOUT).await;
    let Some(Message::Binary(b)) = garbage else {
        panic!("{garbage:?}")
    };
    assert!(
        matches!(postcard::from_bytes(&b).unwrap(), BinServerMsg::Error(e) if e.code == ErrorCode::Malformed)
    );
    bin.send_text("hello".into()).await;
    let Some(Message::Binary(b)) = bin.next_frame(common::TIMEOUT).await else {
        panic!()
    };
    assert!(
        matches!(postcard::from_bytes(&b).unwrap(), BinServerMsg::Error(e) if e.code == ErrorCode::Unsupported)
    );
    bin.send_binary(postcard::to_allocvec(&gateway::protocol::BinClientMsg::Ping).unwrap())
        .await;
    let Some(Message::Binary(b)) = bin.next_frame(common::TIMEOUT).await else {
        panic!()
    };
    assert_eq!(
        postcard::from_bytes::<BinServerMsg>(&b).unwrap(),
        BinServerMsg::Pong
    );

    // A frame just above the default hard cap closes only that socket.
    let mut huge = srv.ws("/ws").await;
    let _ = huge
        .stream
        .send(Message::Text("z".repeat((16 << 10) + 1).into()))
        .await;
    match tokio::time::timeout(common::TIMEOUT, huge.stream.next()).await {
        Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => {}
        other => panic!("oversized frame should close the socket: {other:?}"),
    }
    expect_pong(&mut ws).await;

    // REST: malformed and oversized bodies.
    let (status, body) = srv.rest_raw("POST", "/orders", Body::from("{]")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "malformed");
    let (status, _) = srv
        .rest_raw("POST", "/orders", Body::from("a".repeat(limit + 1)))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = srv.rest("GET", "/book?depth=abc", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = srv.rest("GET", "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_rejects_without_closing() {
    let srv = start(GatewayConfig {
        rate_per_sec: 1,
        rate_burst: 3,
        ..GatewayConfig::default()
    })
    .await;
    let mut ws = srv.ws("/ws").await;
    for _ in 0..5 {
        ws.send_json(json!({"type": "ping"})).await;
    }
    for _ in 0..3 {
        assert_eq!(ws.recv().await, ServerMsg::Pong);
    }
    expect_error(&mut ws, ErrorCode::RateLimited).await;
    assert_eq!(ws.recv().await, ServerMsg::Pong);
    srv.stop().await;
}

#[tokio::test]
async fn sustained_ip_rate_overruns_close_the_socket() {
    let srv = start(GatewayConfig {
        ip_rate_per_sec: 1,
        ip_rate_burst: 2,
        ..GatewayConfig::default()
    })
    .await;
    let mut ws = srv.ws("/ws").await;
    for _ in 0..8 {
        ws.send_json(json!({"type": "ping"})).await;
    }
    assert_eq!(ws.recv().await, ServerMsg::Pong);
    expect_error(&mut ws, ErrorCode::RateLimited).await;
    for _ in 0..3 {
        assert_eq!(ws.recv().await, ServerMsg::Pong);
    }
    expect_policy_close(&mut ws).await;
    srv.stop().await;
}

#[tokio::test]
async fn websocket_control_frame_floods_close_the_socket() {
    let srv = start(GatewayConfig {
        rate_per_sec: 4,
        rate_burst: 2,
        ..GatewayConfig::default()
    })
    .await;
    for control in [
        Message::Ping(Default::default()),
        Message::Pong(Default::default()),
    ] {
        let mut ws = srv.ws("/ws").await;
        for _ in 0..9 {
            ws.stream.send(control.clone()).await.unwrap();
        }
        expect_error(&mut ws, ErrorCode::RateLimited).await;
        expect_policy_close(&mut ws).await;
    }
    srv.stop().await;
}

#[tokio::test]
async fn websocket_byte_flood_hits_connection_budget_before_message_budget() {
    let srv = start(GatewayConfig {
        ws_bytes_per_sec: 16_384,
        ws_byte_burst: 4096,
        ..GatewayConfig::default()
    })
    .await;
    let mut ws = srv.ws("/ws").await;
    let payload = format!("{:4096}", r#"{"type":"ping"}"#);
    for _ in 0..8 {
        ws.send_text(payload.clone()).await;
    }
    assert_eq!(ws.recv().await, ServerMsg::Pong);
    expect_error(&mut ws, ErrorCode::RateLimited).await;
    for _ in 0..3 {
        assert_eq!(ws.recv().await, ServerMsg::Pong);
    }
    expect_policy_close(&mut ws).await;
    srv.stop().await;
}

#[tokio::test]
async fn websocket_byte_budget_is_shared_by_sockets_from_one_ip() {
    let srv = start(GatewayConfig {
        ip_ws_bytes_per_sec: 0,
        ip_ws_byte_burst: 4096,
        ..GatewayConfig::default()
    })
    .await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws/bin").await;
    a.send_text(format!("{:4096}", r#"{"type":"ping"}"#)).await;
    assert_eq!(a.recv().await, ServerMsg::Pong);
    b.send_binary(postcard::to_allocvec(&gateway::protocol::BinClientMsg::Ping).unwrap())
        .await;
    let Some(Message::Binary(reply)) = b.next_frame(common::TIMEOUT).await else {
        panic!("expected binary rate limit error");
    };
    assert!(matches!(
        postcard::from_bytes(&reply).unwrap(),
        BinServerMsg::Error(e) if e.code == ErrorCode::RateLimited
    ));
    expect_policy_close(&mut b).await;
    srv.stop().await;
}

#[tokio::test]
async fn websocket_byte_rejections_preserve_the_shared_request_budget() {
    let payload = r#"{"type":"ping"}"#;
    // Trip each byte bucket independently. The only two IP request tokens
    // should be charged to the two upgrades.
    for (local_burst, ip_burst) in [(1, 4096), (4096, 1)] {
        let srv = start(GatewayConfig {
            ip_rate_per_sec: 0,
            ip_rate_burst: 2,
            ws_byte_burst: local_burst,
            ip_ws_byte_burst: ip_burst,
            ..GatewayConfig::default()
        })
        .await;
        let mut a = srv.ws("/ws").await;
        a.send_text(payload.into()).await;
        expect_error(&mut a, ErrorCode::RateLimited).await;
        expect_policy_close(&mut a).await;
        let _b = srv.ws("/ws").await;
        srv.stop().await;
    }
}

async fn expect_policy_close(ws: &mut Ws) {
    match ws.next_frame(common::TIMEOUT).await {
        Some(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1008),
        other => panic!("expected policy close, got {other:?}"),
    }
}

#[tokio::test]
async fn default_subscription_share_allows_32_feeds_from_one_ip() {
    let srv = start(GatewayConfig::default()).await;
    let mut subscriptions = Vec::new();
    for _ in 0..32 {
        let mut ws = srv.ws("/ws").await;
        ws.subscribe(None).await;
        subscriptions.push(ws);
    }
    let mut extra = srv.ws("/ws").await;
    extra.send_json(json!({"type": "subscribe"})).await;
    expect_error(&mut extra, ErrorCode::SubscriptionLimit).await;
    srv.stop().await;
}

#[tokio::test]
async fn subscription_ip_cap_from_env_preserves_slot_reuse() {
    let mut config = GatewayConfig::default();
    config.apply_transport_env(|key| match key {
        "TICKFORGE_MAX_MD_SUBSCRIBERS" => Some("3".to_owned()),
        "TICKFORGE_MAX_MD_SUBSCRIBERS_PER_IP" => Some("2".to_owned()),
        _ => None,
    });
    let srv = start(config).await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;
    let mut c = srv.ws("/ws").await;
    a.subscribe(None).await;
    a.subscribe(Some(20)).await;
    b.subscribe(None).await;
    c.send_json(json!({"type": "subscribe"})).await;
    expect_error(&mut c, ErrorCode::SubscriptionLimit).await;

    a.send_json(json!({"type": "unsubscribe"})).await;
    assert_eq!(a.recv().await, ServerMsg::Unsubscribed);
    c.subscribe(None).await;
    drop(b);
    tokio::time::timeout(common::TIMEOUT, async {
        while srv.rest("GET", "/stats", None).await.1["md_subscribers"] != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect did not release the subscription slot");
    a.subscribe(None).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_and_global_subscription_caps_are_enforced() {
    let mut config = GatewayConfig {
        max_connections: 2,
        ..GatewayConfig::default()
    };
    config
        .apply_transport_env(|key| (key == "TICKFORGE_MAX_MD_SUBSCRIBERS").then(|| "1".to_owned()));
    let srv = start(config).await;
    let mut a = srv.ws("/ws").await;
    let mut b = srv.ws("/ws").await;
    let url = format!("ws://{}/ws", srv.addr);
    assert!(
        tokio_tungstenite::connect_async(url).await.is_err(),
        "third connection accepted"
    );

    a.subscribe(None).await;
    // Re-subscribing (e.g. switching to conflated) reuses the slot.
    a.subscribe(Some(100)).await;
    b.send_json(json!({"type": "subscribe"})).await;
    expect_error(&mut b, ErrorCode::SubscriptionLimit).await;
    a.send_json(json!({"type": "unsubscribe"})).await;
    assert_eq!(a.recv().await, ServerMsg::Unsubscribed);
    b.subscribe(None).await;
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_sockets_with_going_away() {
    let srv = start(GatewayConfig::default()).await;
    let mut ws = srv.ws("/ws").await;
    ws.subscribe(None).await;
    let mut trader = srv.ws("/ws").await;
    trader
        .send_json(json!({"type": "new_order", "client_order_id": 1, "side": "sell", "order_type": "limit", "price": 70, "qty": 2}))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stop = tokio::spawn(srv.stop());
    // Reports of executed commands arrive before the close frame.
    assert!(matches!(trader.recv().await, ServerMsg::ExecReport(r) if r.kind == ReportKind::Ack));
    match trader.next_frame(common::TIMEOUT).await {
        Some(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1001),
        other => panic!("expected close frame, got {other:?}"),
    }
    match ws.next_frame(common::TIMEOUT).await {
        Some(Message::Text(_)) => {} // the order's delta, published before the close
        other => panic!("expected the delta, got {other:?}"),
    }
    match ws.next_frame(common::TIMEOUT).await {
        Some(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1001),
        other => panic!("expected close frame, got {other:?}"),
    }
    stop.await.unwrap();
}

fn rest_limit(cid: u64, price: i64) -> serde_json::Value {
    json!({"client_order_id": cid, "side": "buy", "order_type": "limit", "price": price, "qty": 1})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_requires_a_session_and_ending_it_cancels_its_orders() {
    let srv = start(GatewayConfig::default()).await;
    let (status, body) =
        common::rest(&srv.router, "POST", "/orders", Some(rest_limit(1, 10))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthorized");
    let (status, _) = srv
        .rest_as("not-a-token", "DELETE", "/orders/1", None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let token = srv.new_token().await;
    let (status, _) = srv
        .rest_as(&token, "POST", "/orders", Some(rest_limit(1, 10)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(srv.server_book().0.bids.get(&10), Some(&1));
    let (status, _) = srv.rest_as(&token, "DELETE", "/session", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let deadline = std::time::Instant::now() + common::TIMEOUT;
    while srv.server_book().0.bids.contains_key(&10) {
        assert!(
            std::time::Instant::now() < deadline,
            "orders of an ended session stayed live"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, _) = srv
        .rest_as(&token, "POST", "/orders", Some(rest_limit(2, 10)))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_rest_sessions_expire_and_their_orders_are_cancelled() {
    let srv = start(GatewayConfig {
        rest_session_idle: Duration::from_millis(300),
        ..GatewayConfig::default()
    })
    .await;
    let token = srv.new_token().await;
    srv.rest_as(&token, "POST", "/orders", Some(rest_limit(1, 11)))
        .await;
    assert!(srv.server_book().0.bids.contains_key(&11));
    let deadline = std::time::Instant::now() + common::TIMEOUT;
    while srv.server_book().0.bids.contains_key(&11) {
        assert!(
            std::time::Instant::now() < deadline,
            "expired session's order stayed live"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, _) = srv.rest_as(&token, "DELETE", "/orders/1", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_orders_per_owner_are_capped() {
    let srv = start(GatewayConfig {
        max_open_orders: 2,
        ..GatewayConfig::default()
    })
    .await;
    let mut ws = srv.ws("/ws").await;
    for cid in 1..=3 {
        ws.send_json(json!({"type": "new_order", "client_order_id": cid, "side": "buy", "order_type": "limit", "price": 50, "qty": 1}))
            .await;
    }
    let mut kinds = Vec::new();
    for _ in 0..3 {
        match ws.recv().await {
            ServerMsg::ExecReport(r) => kinds.push((r.kind, r.reason)),
            other => panic!("{other:?}"),
        }
    }
    // The local reject can overtake the engine's acks.
    kinds.sort_by_key(|k| format!("{k:?}"));
    assert_eq!(
        kinds,
        vec![
            (ReportKind::Ack, None),
            (ReportKind::Ack, None),
            (ReportKind::Rejected, Some(Reason::TooManyOrders))
        ]
    );
    // The cap is per owner: another session may still trade.
    let (status, _) = srv.rest("POST", "/orders", Some(rest_limit(9, 50))).await;
    assert_eq!(status, StatusCode::OK);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_ip_connection_cap() {
    let srv = start(GatewayConfig {
        max_connections_per_ip: 1,
        ..GatewayConfig::default()
    })
    .await;
    let _first = srv.ws("/ws").await;
    let url = format!("ws://{}/ws", srv.addr);
    assert!(
        tokio_tungstenite::connect_async(url).await.is_err(),
        "second connection from the same IP accepted"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_sockets_are_closed_and_responsive_ones_stay() {
    let srv = start(GatewayConfig {
        ping_interval: Duration::from_millis(50),
        idle_timeout: Duration::from_millis(300),
        ..GatewayConfig::default()
    })
    .await;
    let mut silent = srv.ws("/ws").await;
    let mut alive = srv.ws("/ws").await;
    // `alive` keeps reading, so its client answers the server's pings.
    let until = std::time::Instant::now() + Duration::from_millis(700);
    while std::time::Instant::now() < until {
        assert!(alive.try_recv(Duration::from_millis(20)).await.is_none());
    }
    expect_pong(&mut alive).await;
    // `silent` never read, so it never answered: the server closed it (the
    // client sees the 1001 close frame or, having queued pongs, a reset).
    let started = std::time::Instant::now();
    match silent.next_frame(common::TIMEOUT).await {
        Some(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1001),
        None => assert!(
            started.elapsed() < Duration::from_secs(2),
            "silent socket still open"
        ),
        other => panic!("expected idle close, got {other:?}"),
    }
    let (_, stats) = srv.rest("GET", "/stats", None).await;
    assert_eq!(stats["connections"], 1, "{stats}");
    srv.stop().await;
}

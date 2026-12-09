//! Hostile input: integer edge values, pathological JSON, postcard garbage and
//! fragmented frames. None of it may panic the server, hang the bridge or
//! close a socket that stays within the protocol limits.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{start, Ws};
use futures_util::SinkExt;
use gateway::protocol::{BinClientMsg, BinServerMsg, ReportKind, ServerMsg};
use gateway::GatewayConfig;
use serde_json::json;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::Message;

/// Reads until a pong arrives; returns everything before it.
async fn until_pong(ws: &mut Ws) -> Vec<ServerMsg> {
    ws.send_json(json!({"type": "ping"})).await;
    let mut seen = Vec::new();
    loop {
        match ws.recv().await {
            ServerMsg::Pong => return seen,
            other => seen.push(other),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integer_edges_and_pathological_json_are_answered_and_the_socket_survives() {
    let srv = start(GatewayConfig::default()).await;
    let mut ws = srv.ws("/ws").await;
    let deep_array = format!("{}{}", "[".repeat(1500), "]".repeat(1500));
    let deep_object = format!("{}1{}", "{\"a\":".repeat(600), "}".repeat(600));
    let raw = [
        r#"{"type":"new_order","client_order_id":18446744073709551615,"side":"buy","order_type":"limit","price":9223372036854775807,"qty":9223372036854775807}"#.to_string(),
        r#"{"type":"new_order","client_order_id":1,"side":"buy","order_type":"limit","price":-9223372036854775808,"qty":-9223372036854775808}"#.to_string(),
        r#"{"type":"new_order","client_order_id":18446744073709551616,"side":"buy","order_type":"market","qty":1}"#.to_string(),
        r#"{"type":"new_order","client_order_id":1,"side":"buy","order_type":"market","qty":1e400}"#.to_string(),
        r#"{"type":"new_order","client_order_id":1,"side":"buy","order_type":"market","qty":1.5}"#.to_string(),
        r#"{"type":"new_order","client_order_id":1,"side":"buy","order_type":"market","qty":1,"qty":2}"#.to_string(),
        r#"{"type":"amend","order_id":18446744073709551615,"price":null,"qty":9223372036854775807}"#.to_string(),
        r#"{"type":"cancel","order_id":-1}"#.to_string(),
        r#"{"type":"subscribe","conflate_ms":0}"#.to_string(),
        r#"{"type":"subscribe","conflate_ms":18446744073709551615}"#.to_string(),
        r#"{"type":"unsubscribe"}"#.to_string(),
        r#"{"type":null}"#.to_string(),
        r#""ping""#.to_string(),
        "null".to_string(),
        String::new(),
        "\u{feff}{\"type\":\"ping\"}".to_string(),
        deep_array,
        deep_object,
    ];
    for text in &raw {
        assert!(text.len() <= 4096, "test input exceeds the app limit");
        ws.send_text(text.clone()).await;
    }
    let replies = until_pong(&mut ws).await;
    // One reply per message (the subscribe snapshots and `unsubscribed` included).
    assert_eq!(replies.len(), raw.len(), "{replies:#?}");
    // Nothing was accepted by the engine.
    assert!(
        !replies
            .iter()
            .any(|m| matches!(m, ServerMsg::ExecReport(r) if r.kind == ReportKind::Ack)),
        "{replies:#?}"
    );
    assert!(srv.server_book().0.bids.is_empty());

    // REST edges.
    for (method, uri, body, want) in [
        (
            "DELETE",
            "/orders/18446744073709551616",
            None,
            StatusCode::BAD_REQUEST,
        ),
        ("DELETE", "/orders/-1", None, StatusCode::BAD_REQUEST),
        ("DELETE", "/orders/0", None, StatusCode::NOT_FOUND),
        (
            "DELETE",
            "/orders/18446744073709551615",
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            "PATCH",
            "/orders/1",
            Some(json!({"qty": i64::MIN})),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "GET",
            "/book?depth=18446744073709551615",
            None,
            StatusCode::OK,
        ),
        (
            "GET",
            "/book?depth=99999999999999999999999",
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "POST",
            "/orders",
            Some(
                json!({"client_order_id": 1, "side": "buy", "order_type": "limit", "price": i64::MAX, "qty": 1}),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, _) = srv.rest(method, uri, body).await;
        assert_eq!(status, want, "{method} {uri}");
    }

    assert!(until_pong(&mut ws).await.is_empty());
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postcard_garbage_never_kills_the_binary_socket() {
    let srv = start(GatewayConfig::default()).await;
    let mut bin = srv.ws("/ws/bin").await;
    let mut state = 0x1234_5678_9abc_def0_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut frames = vec![
        Vec::new(),
        vec![0],
        vec![0xff; 64],
        // Varint that never terminates, then truncated payloads.
        vec![0x80; 32],
        vec![
            0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01,
        ],
    ];
    for _ in 0..2000 {
        let len = (next() % 40) as usize;
        frames.push((0..len).map(|_| next() as u8).collect());
    }
    for f in &frames {
        bin.send_binary(f.clone()).await;
    }
    bin.send_binary(postcard::to_allocvec(&BinClientMsg::Ping).unwrap())
        .await;
    let mut replies = 0;
    loop {
        match bin.next_frame(common::TIMEOUT).await {
            Some(Message::Binary(b)) => {
                match postcard::from_bytes::<BinServerMsg>(&b).expect("server frame decodes") {
                    BinServerMsg::Pong => break,
                    _ => replies += 1,
                }
            }
            other => panic!("binary socket died after {replies} replies: {other:?}"),
        }
    }
    // Reports of decodable orders may trail the pong.
    while let Some(Message::Binary(_)) = bin.next_frame(Duration::from_millis(500)).await {
        replies += 1;
    }
    assert!(replies >= frames.len(), "{replies} < {}", frames.len());

    // The gateway is still healthy for everyone else.
    let (status, _) = srv.rest("GET", "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fragmented_message_beyond_the_hard_limit_closes_only_that_socket() {
    let config = GatewayConfig::default();
    let hard = config.ws_hard_limit_bytes;
    let srv = start(config).await;
    let mut bystander = srv.ws("/ws").await;

    // Many small fragments under the 4 KiB app limit each, summing past it:
    // reassembled, the message must get a `too_large` error, not a close.
    let mut frag = srv.ws("/ws").await;
    let piece = vec![b'a'; 1024];
    frag.stream
        .send(Message::Frame(Frame::message(
            piece.clone(),
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    for i in 0..8 {
        frag.stream
            .send(Message::Frame(Frame::message(
                piece.clone(),
                OpCode::Data(Data::Continue),
                i == 7,
            )))
            .await
            .unwrap();
    }
    match frag.recv().await {
        ServerMsg::Error(e) => assert_eq!(e.code, gateway::protocol::ErrorCode::TooLarge),
        other => panic!("{other:?}"),
    }

    // Each frame is below the hard limit, but their combined message exceeds it.
    let chunk = vec![b'b'; 1024];
    let n = hard / chunk.len() + 1;
    let mut sent_all = true;
    for i in 0..n {
        let op = if i == 0 {
            OpCode::Data(Data::Text)
        } else {
            OpCode::Data(Data::Continue)
        };
        if frag
            .stream
            .send(Message::Frame(Frame::message(
                chunk.clone(),
                op,
                i + 1 == n,
            )))
            .await
            .is_err()
        {
            sent_all = false;
            break;
        }
    }
    if sent_all {
        assert!(
            !matches!(
                frag.next_frame(Duration::from_secs(5)).await,
                Some(Message::Text(_))
            ),
            "socket survived a message over the hard limit"
        );
    }

    bystander.send_json(json!({"type": "ping"})).await;
    assert_eq!(bystander.recv().await, ServerMsg::Pong);
    srv.stop().await;
}

//! Isolation between clients: one client must not be able to act on, or
//! disrupt, another client's orders and connection.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{start, Ws};
use gateway::protocol::{
    BinClientMsg, BinServerMsg, CancelReq, ExecReport, Reason, ReportKind, ServerMsg,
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

fn ask_qty_at(srv: &common::TestServer, price: i64) -> Option<i64> {
    srv.server_book().0.asks.get(&price).copied()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_orders_cannot_be_amended_or_cancelled_from_any_endpoint() {
    let srv = start(GatewayConfig::default()).await;
    let mut owner = srv.ws("/ws").await;
    owner.send_json(limit(11, "sell", 500, 7)).await;
    let ack = report(&mut owner).await;
    assert_eq!(ack.kind, ReportKind::Ack);
    let id = ack.order_id.unwrap();

    // JSON socket: amend (price and size), cancel, plus neighbouring ids.
    let mut other = srv.ws("/ws").await;
    for msg in [
        json!({"type": "amend", "order_id": id, "price": 1, "qty": 1}),
        json!({"type": "amend", "order_id": id, "qty": 1_000_000}),
        json!({"type": "cancel", "order_id": id}),
        json!({"type": "cancel", "order_id": id + 1}),
        json!({"type": "cancel", "order_id": 0}),
        json!({"type": "cancel", "order_id": u64::MAX}),
    ] {
        other.send_json(msg).await;
        let r = report(&mut other).await;
        assert_eq!(
            (r.kind, r.reason, r.client_order_id, r.side, r.price),
            (
                ReportKind::Rejected,
                Some(Reason::UnknownOrder),
                0,
                None,
                None
            ),
            "foreign/unknown ids must be indistinguishable: {r:?}"
        );
    }

    // Binary socket.
    let mut bin = srv.ws("/ws/bin").await;
    bin.send_binary(
        postcard::to_allocvec(&BinClientMsg::Cancel(CancelReq { order_id: id })).unwrap(),
    )
    .await;
    let Some(Message::Binary(b)) = bin.next_frame(common::TIMEOUT).await else {
        panic!("no binary reply")
    };
    assert!(matches!(
        postcard::from_bytes::<BinServerMsg>(&b).unwrap(),
        BinServerMsg::ExecReport(r) if r.reason == Some(Reason::UnknownOrder)
    ));

    // REST.
    let (status, _) = srv.rest("DELETE", &format!("/orders/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = srv
        .rest(
            "PATCH",
            &format!("/orders/{id}"),
            Some(json!({"price": 1, "qty": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Nothing reached the owner and the order is untouched.
    assert!(owner.try_recv(Duration::from_millis(200)).await.is_none());
    assert_eq!(ask_qty_at(&srv, 500), Some(7));
    srv.stop().await;
}

/// Two independent REST callers share one owner, so either can cancel or
/// amend the other's resting orders by id (ids are sequential, easy to guess).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_caller_cannot_cancel_another_rest_callers_order() {
    let srv = start(GatewayConfig::default()).await;
    let (status, body) = srv
        .rest(
            "POST",
            "/orders",
            Some(json!({"client_order_id": 1, "side": "sell", "order_type": "limit", "price": 900, "qty": 3})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let id = body["reports"][0]["order_id"].as_u64().unwrap();

    // A different caller (its own session token) guesses the id.
    let other = srv.new_token().await;
    let (status, _) = srv
        .rest_as(&other, "DELETE", &format!("/orders/{id}"), None)
        .await;
    let still_resting = ask_qty_at(&srv, 900);
    srv.stop().await;
    assert_eq!(
        (status, still_resting),
        (StatusCode::NOT_FOUND, Some(3)),
        "an unrelated REST caller cancelled someone else's order"
    );
}

/// After a socket closes, its resting orders stay in the book but no
/// connection can ever cancel them again (a new socket is a new owner).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orders_of_a_closed_socket_do_not_stay_live_and_uncancellable() {
    let srv = start(GatewayConfig::default()).await;
    let mut ws = srv.ws("/ws").await;
    ws.send_json(limit(1, "buy", 42, 5)).await;
    let id = report(&mut ws).await.order_id.unwrap();
    ws.stream.close(None).await.unwrap();
    drop(ws);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut again = srv.ws("/ws").await;
    again
        .send_json(json!({"type": "cancel", "order_id": id}))
        .await;
    let r = report(&mut again).await;
    let resting = srv.server_book().0.bids.get(&42).copied();
    srv.stop().await;
    assert!(
        resting.is_none() || r.kind == ReportKind::Cancelled,
        "order {id} of a closed socket is still live ({resting:?}) and its \
         owner can no longer cancel it ({r:?})"
    );
}

/// A taker that sweeps many of a maker's resting orders in one command makes
/// the bridge emit all their fills at once. The maker is reading, yet its
/// report queue overflows and the gateway closes its socket with 1008.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_clients_sweep_does_not_disconnect_a_reading_maker() {
    const ORDERS: usize = 300;
    let srv = start(GatewayConfig {
        session_queue: 64,
        ..GatewayConfig::default()
    })
    .await;
    let mut maker = srv.ws("/ws").await;
    for i in 0..ORDERS {
        maker.send_json(limit(i as u64, "sell", 100, 1)).await;
        assert_eq!(report(&mut maker).await.kind, ReportKind::Ack);
    }

    let mut taker = srv.ws("/ws").await;
    taker
        .send_json(json!({"type": "new_order", "client_order_id": 1, "side": "buy", "order_type": "market", "qty": ORDERS}))
        .await;

    let mut fills = 0;
    let mut closed = None;
    while fills < ORDERS {
        match maker.next_frame(common::TIMEOUT).await {
            Some(Message::Text(t)) => {
                let msg: ServerMsg = serde_json::from_str(&t).unwrap();
                if matches!(msg, ServerMsg::ExecReport(r) if r.kind == ReportKind::Fill) {
                    fills += 1;
                }
            }
            Some(Message::Close(frame)) => {
                closed = frame.map(|f| u16::from(f.code));
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    srv.stop().await;
    assert_eq!(
        (fills, closed),
        (ORDERS, None),
        "maker that was reading got disconnected by another client's sweep"
    );
}

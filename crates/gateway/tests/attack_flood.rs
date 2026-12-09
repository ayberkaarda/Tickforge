//! Resource abuse: a client that stops reading its socket, and the server-side
//! feed lagging behind a slow subscriber.

mod common;

use std::time::{Duration, Instant};

use common::{start, Flow, Ws};
use gateway::md::L2Book;
use gateway::protocol::{ReportKind, ServerMsg, StatsResponse};
use gateway::GatewayConfig;
use serde_json::json;

async fn connections(srv: &common::TestServer) -> usize {
    let (_, body) = srv.rest("GET", "/stats", None).await;
    serde_json::from_value::<StatsResponse>(body)
        .unwrap()
        .connections
}

async fn ack(ws: &mut Ws) -> u64 {
    match ws.recv().await {
        ServerMsg::ExecReport(r) if r.kind == ReportKind::Ack => r.order_id.unwrap(),
        other => panic!("expected ack, got {other:?}"),
    }
}

/// A client stops reading while the server has a lot to send it. Its socket
/// task blocks inside `send`, so neither the bridge's kill (report queue full)
/// nor anything else releases the connection slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_stops_reading_is_closed_and_releases_its_slot() {
    const LEVELS: i64 = 4000;
    // Decisions 1/2/7: the stall is now detected by the write timeout and the
    // report-grace rule (shortened here), snapshots are rate limited and
    // depth capped (relaxed here so the flood still happens), and owners have
    // an order cap (raised for the 4000-level book).
    let srv = start(GatewayConfig {
        session_queue: 4,
        write_timeout: Duration::from_secs(1),
        report_grace: Duration::from_secs(1),
        snapshot_burst: 1000,
        snapshot_max_depth: 10_000,
        max_open_orders: 10_000,
        // The far-away asks below are outside any price band around this book.
        risk: gateway::RiskConfig::disabled(),
        ..GatewayConfig::default()
    })
    .await;

    // A deep book makes every snapshot large (~100 KB of JSON).
    let mut builder = srv.ws("/ws").await;
    for i in 0..LEVELS {
        builder
            .send_json(json!({"type": "new_order", "client_order_id": i, "side": "buy", "order_type": "limit", "price": 1 + i, "qty": 1}))
            .await;
        ack(&mut builder).await;
    }

    let mut slow = srv.ws("/ws").await;
    for i in 0..10 {
        slow.send_json(json!({"type": "new_order", "client_order_id": i, "side": "sell", "order_type": "limit", "price": 1_000_000, "qty": 1}))
            .await;
        ack(&mut slow).await;
    }
    let before = connections(&srv).await;
    assert_eq!(before, 2);

    // Ask for far more than the socket buffers hold, then never read again.
    for _ in 0..400 {
        slow.send_json(json!({"type": "snapshot"})).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Fill the slow client's ten asks (over REST, so no other socket gets a
    // burst): its report queue (4) overflows and the bridge asks the socket
    // task to close it.
    let (status, _) = srv
        .rest(
            "POST",
            "/orders",
            Some(
                json!({"client_order_id": 9999, "side": "buy", "order_type": "market", "qty": 10}),
            ),
        )
        .await;
    assert!(status.is_success());

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut now = before;
    while Instant::now() < deadline {
        now = connections(&srv).await;
        if now < before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stopped = tokio::time::timeout(Duration::from_secs(10), srv.stop()).await;
    drop(slow);
    assert!(
        stopped.is_ok(),
        "graceful shutdown hung on the stuck socket"
    );
    assert!(
        now < before,
        "connection that stopped reading still holds its slot ({now} connections)"
    );
}

/// The broadcast buffer is tiny, so subscribers really lag server-side. Raw
/// and conflated clients must both see the gap and converge after a resync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_side_lag_is_visible_and_recoverable_for_raw_and_conflated() {
    let srv = start(GatewayConfig {
        md_buffer: 4,
        // One owner trades with itself here; self-trade prevention is off.
        default_stp: gateway::protocol::StpMode::None,
        ..GatewayConfig::default()
    })
    .await;
    let mut raw = srv.ws("/ws").await;
    let mut conf = srv.ws("/ws").await;
    let raw_snap = raw.subscribe(None).await;
    let conf_snap = conf.subscribe(Some(10)).await;

    let router = srv.router.clone();
    let token = srv.token.clone();
    let traffic = tokio::spawn(async move {
        let mut flow = Flow::new(99);
        for cid in 1..=600 {
            let (status, _) =
                common::rest_as(&router, &token, "POST", "/orders", Some(flow.order(cid, 6))).await;
            assert!(status.is_success());
        }
    });
    // Let the feed run ahead of both subscribers.
    tokio::time::sleep(Duration::from_millis(300)).await;

    struct Client {
        book: L2Book,
        last: u64,
        waiting: bool,
        gaps: u64,
    }
    let mut r = Client {
        book: L2Book::default(),
        last: raw_snap.seq,
        waiting: false,
        gaps: 0,
    };
    r.book.load(&raw_snap);
    let mut c = Client {
        book: L2Book::default(),
        last: conf_snap.seq,
        waiting: false,
        gaps: 0,
    };
    c.book.load(&conf_snap);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "subscribers never converged: feed {} raw {}/{}/{} conflated {}/{}/{} traffic done {}",
            srv.feed_seq(),
            r.last,
            r.waiting,
            r.gaps,
            c.last,
            c.waiting,
            c.gaps,
            traffic.is_finished()
        );
        while let Some(msg) = raw.try_recv(Duration::from_millis(5)).await {
            match msg {
                ServerMsg::Snapshot(s) => {
                    r.book.load(&s);
                    r.last = s.seq;
                    r.waiting = false;
                }
                ServerMsg::Delta(d) if !r.waiting && d.seq > r.last => {
                    if d.seq != r.last + 1 {
                        r.gaps += 1;
                        r.waiting = true;
                        raw.send_json(json!({"type": "snapshot"})).await;
                    } else {
                        r.book.set(d.side, d.price, d.qty);
                        r.last = d.seq;
                    }
                }
                ServerMsg::Trade(t) if !r.waiting && t.seq > r.last => {
                    if t.seq != r.last + 1 {
                        r.gaps += 1;
                        r.waiting = true;
                        raw.send_json(json!({"type": "snapshot"})).await;
                    } else {
                        r.last = t.seq;
                    }
                }
                ServerMsg::Delta(_) | ServerMsg::Trade(_) => {}
                other => panic!("raw: {other:?}"),
            }
        }
        while let Some(msg) = conf.try_recv(Duration::from_millis(5)).await {
            match msg {
                ServerMsg::Snapshot(s) => {
                    c.book.load(&s);
                    c.last = s.seq;
                    c.waiting = false;
                }
                ServerMsg::Conflated(m) if !c.waiting => {
                    if m.from_seq != c.last + 1 {
                        assert!(m.from_seq > c.last + 1, "conflated overlap: {m:?}");
                        c.gaps += 1;
                        c.waiting = true;
                        conf.send_json(json!({"type": "snapshot"})).await;
                    } else {
                        for l in &m.levels {
                            c.book.set(l.side, l.price, l.qty);
                        }
                        c.last = m.seq;
                    }
                }
                ServerMsg::Conflated(_) => {}
                other => panic!("conflated: {other:?}"),
            }
        }
        let seq = srv.feed_seq();
        if traffic.is_finished() && !r.waiting && !c.waiting && r.last == seq && c.last == seq {
            break;
        }
    }
    traffic.await.unwrap();
    let (book, _) = srv.server_book();
    srv.stop().await;
    assert!(
        r.gaps > 0,
        "raw subscriber never lagged; test is not exercising lag"
    );
    assert_eq!(r.book, book, "raw book diverged");
    assert_eq!(c.book, book, "conflated book diverged");
}

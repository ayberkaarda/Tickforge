//! Market-data feed: gap detection + snapshot resync, and conflation.

mod common;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use common::{start, Flow, Ws};
use gateway::md::L2Book;
use gateway::protocol::ServerMsg;
use gateway::GatewayConfig;

/// Sends `n` orders through REST, pausing now and then so the feed is spread
/// over time. Returns when every order has been processed.
async fn drive(router: axum::Router, token: String, n: u64, spread: u64, seed: u64) {
    let mut flow = Flow::new(seed);
    for cid in 1..=n {
        let (status, _) = common::rest_as(
            &router,
            &token,
            "POST",
            "/orders",
            Some(flow.order(cid, spread)),
        )
        .await;
        assert!(status.is_success(), "order {cid}: {status}");
        if cid.is_multiple_of(25) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Raw subscriber that deliberately drops messages, detects the gaps and
/// resyncs from snapshots.
struct GapClient {
    book: L2Book,
    last: u64,
    awaiting_snapshot: bool,
    received: u64,
    dropped: u64,
    gaps: u64,
    resyncs: u64,
}

impl GapClient {
    const DROP_AT: [u64; 3] = [20, 90, 200];

    async fn handle(&mut self, ws: &mut Ws, msg: ServerMsg) {
        let seq = match &msg {
            ServerMsg::Snapshot(s) => {
                self.book.load(s);
                self.last = s.seq;
                self.awaiting_snapshot = false;
                self.resyncs += 1;
                return;
            }
            ServerMsg::Delta(d) => d.seq,
            ServerMsg::Trade(t) => t.seq,
            other => panic!("unexpected {other:?}"),
        };
        self.received += 1;
        if Self::DROP_AT.contains(&self.received) {
            self.dropped += 1;
            return;
        }
        if self.awaiting_snapshot || seq <= self.last {
            return;
        }
        if seq != self.last + 1 {
            self.gaps += 1;
            self.awaiting_snapshot = true;
            ws.send_json(serde_json::json!({"type": "snapshot"})).await;
            return;
        }
        if let ServerMsg::Delta(d) = msg {
            self.book.set(d.side, d.price, d.qty);
        }
        self.last = seq;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_feed_messages_are_detected_and_resynced_from_snapshot() {
    let srv = start(GatewayConfig {
        // One owner trades with itself here; self-trade prevention is off.
        default_stp: gateway::protocol::StpMode::None,
        ..GatewayConfig::default()
    })
    .await;
    let mut ws = srv.ws("/ws").await;
    let snap = ws.subscribe(None).await;
    let mut client = GapClient {
        book: L2Book::default(),
        last: snap.seq,
        awaiting_snapshot: false,
        received: 0,
        dropped: 0,
        gaps: 0,
        resyncs: 0,
    };
    client.book.load(&snap);

    let traffic = tokio::spawn(drive(srv.router.clone(), srv.token.clone(), 400, 5, 7));

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "client never converged");
        if let Some(msg) = ws.try_recv(Duration::from_millis(100)).await {
            client.handle(&mut ws, msg).await;
        }
        if traffic.is_finished() && !client.awaiting_snapshot && client.last == srv.feed_seq() {
            break;
        }
    }
    traffic.await.unwrap();

    let (server_book, server_seq) = srv.server_book();
    assert_eq!(client.last, server_seq);
    assert_eq!(client.dropped, 3);
    assert!(client.gaps >= 1, "no gap detected");
    assert_eq!(client.resyncs, client.gaps);
    assert_eq!(client.book, server_book);
    assert!(!server_book.bids.is_empty() && !server_book.asks.is_empty());

    // The REST snapshot agrees too.
    let (_, rest) = srv.rest("GET", "/book?depth=10000", None).await;
    let rest: gateway::protocol::BookSnapshot = serde_json::from_value(rest).unwrap();
    let mut rest_book = L2Book::default();
    rest_book.load(&rest);
    assert_eq!(rest_book, client.book);
    srv.stop().await;
}

/// Applies a raw stream until `target` seq; returns the book and delta count.
async fn follow_raw(mut ws: Ws, target: u64, mut book: L2Book, mut last: u64) -> (L2Book, u64) {
    let mut deltas = 0;
    while last < target {
        match ws.recv().await {
            ServerMsg::Delta(d) => {
                assert_eq!(d.seq, last + 1, "raw subscriber saw a gap");
                book.set(d.side, d.price, d.qty);
                last = d.seq;
                deltas += 1;
            }
            ServerMsg::Trade(t) => {
                assert_eq!(t.seq, last + 1, "raw subscriber saw a gap");
                last = t.seq;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    (book, deltas)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflated_subscriber_gets_one_update_per_level_per_interval_and_same_book() {
    const INTERVAL_MS: u64 = 50;
    let srv = start(GatewayConfig {
        // One owner trades with itself here; self-trade prevention is off.
        default_stp: gateway::protocol::StpMode::None,
        ..GatewayConfig::default()
    })
    .await;

    let mut raw = srv.ws("/ws").await;
    let raw_snap = raw.subscribe(None).await;
    let mut conf = srv.ws("/ws").await;
    let conf_snap = conf.subscribe(Some(INTERVAL_MS)).await;

    let began = Instant::now();
    drive(srv.router.clone(), srv.token.clone(), 1500, 2, 11).await;
    let target = srv.feed_seq();
    assert!(target > 1000, "feed too short: {target}");

    let mut raw_book = L2Book::default();
    raw_book.load(&raw_snap);
    let raw_task = tokio::spawn(follow_raw(raw, target, raw_book, raw_snap.seq));

    let mut book = L2Book::default();
    book.load(&conf_snap);
    let mut last = conf_snap.seq;
    let mut messages = 0u64;
    let mut level_updates = 0u64;
    let mut trades = 0u64;
    while last < target {
        let ServerMsg::Conflated(c) = conf.recv().await else {
            panic!("conflated subscriber got a non-conflated message");
        };
        assert_eq!(c.from_seq, last + 1, "conflated stream not contiguous");
        let mut seen = HashSet::new();
        for l in &c.levels {
            assert!(
                seen.insert((l.side, l.price)),
                "level repeated in one interval"
            );
            book.set(l.side, l.price, l.qty);
        }
        level_updates += c.levels.len() as u64;
        trades += c.trades.len() as u64 + c.trades_omitted;
        last = c.seq;
        messages += 1;
    }
    let elapsed_ms = began.elapsed().as_millis() as u64;
    let (raw_book, raw_deltas) = raw_task.await.unwrap();

    let (server_book, _) = srv.server_book();
    assert_eq!(raw_book, server_book);
    assert_eq!(book, raw_book, "conflated book differs from raw book");
    assert!(
        messages <= elapsed_ms / INTERVAL_MS + 2,
        "{messages} conflated messages in {elapsed_ms} ms"
    );
    assert!(
        level_updates < raw_deltas,
        "conflation saved nothing: {level_updates} vs {raw_deltas}"
    );
    assert!(trades > 0);
    srv.stop().await;
}

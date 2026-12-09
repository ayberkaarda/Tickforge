//! Gateway with an input journal (M1): the journal holds exactly the book the
//! gateway showed, and a restarted gateway continues sequence numbers and
//! order ids instead of starting over.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use axum::http::StatusCode;
use common::start;
use engine::journal::{self, JournalConfig};
use engine::OrderBook;
use gateway::protocol::{ExecReport, OrderResponse, ReportKind};
use gateway::GatewayConfig;
use serde_json::{json, Value};

/// Removes the journal directory when the test ends, pass or fail.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reports(body: Value) -> Vec<ExecReport> {
    serde_json::from_value::<OrderResponse>(body)
        .expect("order response")
        .reports
}

fn order(cid: u64, side: &str, price: i64, qty: i64) -> Value {
    json!({"client_order_id": cid, "side": side, "order_type": "limit", "price": price, "qty": qty})
}

fn journaled(dir: &PathBuf) -> GatewayConfig {
    GatewayConfig {
        journal: Some(JournalConfig {
            fsync_interval: Duration::from_millis(1),
            snapshot_every: 4,
            ..JournalConfig::new(dir)
        }),
        ..GatewayConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_recovers_the_journal_and_continues_ids_and_sequence() {
    let dir = std::env::temp_dir().join(format!("tickforge-gw-journal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = Cleanup(dir.clone());
    let limits = GatewayConfig::default().engine.limits;

    // First run: a few resting orders, one trade, one cancel.
    let srv = start(journaled(&dir)).await;
    let mut last_id = 0;
    let mut last_seq = 0;
    for (cid, side, price, qty) in [
        (1, "sell", 101, 5),
        (2, "sell", 102, 7),
        (3, "buy", 99, 4),
        (4, "buy", 101, 2),
        (5, "buy", 98, 1),
    ] {
        let (status, body) = srv
            .rest("POST", "/orders", Some(order(cid, side, price, qty)))
            .await;
        assert_eq!(status, StatusCode::OK);
        for r in reports(body) {
            last_id = last_id.max(r.order_id.unwrap_or(0));
            last_seq = last_seq.max(r.engine_seq);
        }
    }
    let (status, body) = srv
        .rest("DELETE", &format!("/orders/{last_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    last_seq = last_seq.max(reports(body)[0].engine_seq);
    let (_, shown) = srv.rest("GET", "/book?depth=10", None).await;
    srv.stop().await;

    // The journal on disk rebuilds exactly the book the gateway showed.
    let recovered = journal::recover::<OrderBook>(&dir, limits).expect("recover");
    assert_eq!(recovered.report.last_seq, last_seq);
    assert_eq!(recovered.report.max_order_id, last_id);
    let depth = recovered.engine.book().depth(10);
    let levels = |side: &[engine::LevelView]| -> Value {
        side.iter()
            .map(|l| json!({"price": l.price.0, "qty": l.qty.0}))
            .collect()
    };
    assert_eq!(levels(&depth.bids), shown["bids"]);
    assert_eq!(levels(&depth.asks), shown["asks"]);
    assert!(!recovered.engine.book().is_empty());

    // Second run: the old owners are gone, so their orders were cancelled
    // (through the journal); ids and sequence numbers continue.
    let srv = start(journaled(&dir)).await;
    let (_, book) = srv.rest("GET", "/book?depth=10", None).await;
    assert_eq!(book["bids"], json!([]));
    assert_eq!(book["asks"], json!([]));
    let (status, body) = srv
        .rest("POST", "/orders", Some(order(9, "sell", 105, 3)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let ack = &reports(body)[0];
    assert_eq!(ack.kind, ReportKind::Ack);
    assert!(ack.order_id.unwrap() > last_id, "order id reused: {ack:?}");
    assert!(ack.engine_seq > last_seq, "sequence restarted: {ack:?}");
    let new_id = ack.order_id.unwrap();
    srv.stop().await;

    let recovered = journal::recover::<OrderBook>(&dir, limits).expect("recover");
    let resting = recovered.engine.book().resting_orders();
    assert_eq!(resting.len(), 1);
    assert_eq!(resting[0].id.0, new_id);
}

/// Places one resting order and returns the id the gateway gave it.
async fn first_order_id(srv: &common::TestServer) -> u64 {
    let (status, body) = srv
        .rest("POST", "/orders", Some(order(1, "buy", 90, 1)))
        .await;
    assert_eq!(status, StatusCode::OK);
    reports(body)[0].order_id.expect("an ack with an order id")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn order_ids_are_never_reissued_after_runs_that_journaled_nothing() {
    let dir = std::env::temp_dir().join(format!("tickforge-gw-ids-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = Cleanup(dir.clone());
    let config = journaled(&dir);
    let lost = config.journal.as_ref().unwrap().max_lost_on_crash();

    // A run on a fresh journal could have handed out ids from 1 and lost
    // them all in a crash before anything reached the disk.
    start(journaled(&dir)).await.stop().await;
    let srv = start(journaled(&dir)).await;
    let first = first_order_id(&srv).await;
    assert!(
        first > lost,
        "id {first} may have been issued by the previous run"
    );
    srv.stop().await;

    // The same after a run with history: a run that journals nothing may
    // still have issued ids above the reservation it started from, so the
    // next start must reserve past those too.
    start(journaled(&dir)).await.stop().await;
    let srv = start(journaled(&dir)).await;
    let next = first_order_id(&srv).await;
    assert!(
        next > first + 2 * lost,
        "id {next} may have been issued by the run before (first was {first})"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stats_report_how_far_the_journal_has_written() {
    let dir = std::env::temp_dir().join(format!("tickforge-gw-written-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = Cleanup(dir.clone());

    let srv = start(journaled(&dir)).await;
    let mut last_seq = 0;
    for (cid, side, price, qty) in [(1, "sell", 101, 5), (2, "buy", 99, 4)] {
        let (status, body) = srv
            .rest("POST", "/orders", Some(order(cid, side, price, qty)))
            .await;
        assert_eq!(status, StatusCode::OK);
        for r in reports(body) {
            last_seq = last_seq.max(r.engine_seq);
        }
    }
    // The writer hands each drained batch to the OS right away.
    let mut written = 0;
    for _ in 0..200 {
        let (_, stats) = srv.rest("GET", "/stats", None).await;
        written = stats["journal_written_seq"]
            .as_u64()
            .expect("journal_written_seq");
        if written >= last_seq {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(written, last_seq);
    srv.stop().await;

    // Without a journal the field is absent.
    let plain = start(GatewayConfig::default()).await;
    let (_, stats) = plain.rest("GET", "/stats", None).await;
    assert!(stats.get("journal_written_seq").is_none(), "{stats}");
    plain.stop().await;
}

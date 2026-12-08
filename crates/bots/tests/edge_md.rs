//! Market-data client edge cases: gap handling through the public `BookSync`
//! and a feed whose subscribe is refused by the gateway.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bots::md::{self, BookSync, SyncOutcome, Top};
use bots::rng::Rng;
use bots::{Account, BotKind};
use engine::Side;
use futures_util::{SinkExt, StreamExt};
use gateway::protocol::{BookDelta, BookSnapshot, ConflatedMsg, Level, ServerMsg};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

fn snap(seq: u64) -> ServerMsg {
    ServerMsg::Snapshot(BookSnapshot {
        seq,
        engine_seq: 0,
        bids: vec![Level { price: 99, qty: 5 }],
        asks: vec![Level { price: 101, qty: 5 }],
    })
}

fn batch(from_seq: u64, seq: u64) -> ServerMsg {
    ServerMsg::Conflated(ConflatedMsg {
        from_seq,
        seq,
        engine_seq: 0,
        levels: vec![],
        trades: vec![],
        trades_omitted: 0,
    })
}

#[test]
fn feed_before_snapshot_and_straddling_batches() {
    let mut s = BookSync::default();
    let mut n = 0;
    assert!(!s.top().live);
    assert_eq!(s.apply(&batch(1, 3), &mut n), SyncOutcome::Ignored);
    assert_eq!(s.apply(&snap(10), &mut n), SyncOutcome::Updated);
    // A batch straddling the snapshot is a gap.
    assert_eq!(s.apply(&batch(8, 12), &mut n), SyncOutcome::Resync);
    assert_eq!(s.apply(&snap(12), &mut n), SyncOutcome::Updated);
    assert!(s.top().live);
    // Raw deltas follow the same rules.
    let delta = |seq| {
        ServerMsg::Delta(BookDelta {
            seq,
            engine_seq: 0,
            side: Side::Buy,
            price: 98,
            qty: 1,
        })
    };
    assert_eq!(s.apply(&delta(12), &mut n), SyncOutcome::Ignored);
    assert_eq!(s.apply(&delta(13), &mut n), SyncOutcome::Updated);
    assert_eq!(s.apply(&delta(15), &mut n), SyncOutcome::Resync);
    assert!(!s.top().live);
}

/// The gateway answers the subscribe with an error (`subscription_limit`, or
/// `rate_limited` from the shared per-IP bucket) and keeps the socket open.
/// The feed should try again instead of staying dark for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_subscribe_is_retried() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(t) = msg {
                        if t.contains("subscribe") || t.contains("snapshot") {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let err =
                                r#"{"type":"error","code":"subscription_limit","message":"full"}"#;
                            if ws.send(Message::Text(err.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });

    let (tx, rx) = watch::channel(Top::default());
    let shutdown = CancellationToken::new();
    let feed = tokio::spawn(md::run(
        format!("ws://{addr}"),
        50,
        tx,
        Arc::new(AtomicU64::new(0)),
        Account::new("md".into(), BotKind::MarketData),
        shutdown.clone(),
        Rng::new(1),
    ));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let attempts = requests.load(Ordering::SeqCst);
    let live = rx.borrow().live;
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), feed).await;
    server.abort();

    assert!(!live);
    assert!(
        attempts >= 2,
        "subscribe refused once and never retried ({attempts} request(s) in 3 s): \
         takers and whale stay idle"
    );
}

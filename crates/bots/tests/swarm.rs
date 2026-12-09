//! End to end: an in-process gateway plus a small swarm for a few seconds.

use std::net::SocketAddr;
use std::time::Duration;

use bots::{Config, Swarm};
use gateway::GatewayConfig;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bots_keep_a_two_sided_market_trading() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let gw = gateway::Gateway::start(GatewayConfig::default()).unwrap();
    let state = gw.state().clone();
    let drain = state.clone();
    let (stop_gw, gw_stopped) = oneshot::channel::<()>();
    let app = gw.router();
    let server = tokio::spawn(async move {
        axum_serve(listener, app, async move {
            let _ = gw_stopped.await;
            drain.drain().await;
        })
        .await;
        gw.shutdown().await;
    });

    let config = Config {
        gateway_url: format!("ws://{addr}"),
        makers: 3,
        takers: 3,
        whale: true,
        target_ops: 400.0,
        seed: 7,
        whale_interval: Duration::from_millis(1500),
        log_interval: Duration::from_secs(60),
        ..Config::default()
    };
    let shutdown = CancellationToken::new();
    let swarm = Swarm::start(&config, shutdown.clone());

    // Warm-up: connections and the first ladders.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (mut samples, mut two_sided, mut deep) = (0u32, 0u32, 0u32);
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < end {
        let book = state.market_data().snapshot(5);
        samples += 1;
        if !book.bids.is_empty() && !book.asks.is_empty() {
            two_sided += 1;
        }
        if book.bids.len() >= 3 && book.asks.len() >= 3 {
            deep += 1;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let all_connected = swarm.accounts().iter().all(|a| a.snapshot().connected);
    let trades_seen = swarm.trades_seen();
    let commands = state.stats().commands_total();

    let accounts = swarm.stop().await;
    // Every socket closed: cancel-on-disconnect empties the book.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = state.market_data().snapshot(10);
    let _ = stop_gw.send(());
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("gateway shut down")
        .unwrap();

    eprintln!(
        "two-sided {two_sided}/{samples}, deep {deep}, trades {trades_seen}, commands {commands}, accounts {accounts:#?}"
    );
    assert!(all_connected, "every bot connected: {accounts:?}");
    for (name, s) in &accounts {
        assert_eq!(s.disconnects, 0, "{name} was disconnected: {s:?}");
    }
    let fills: u64 = accounts.iter().map(|(_, s)| s.fills).sum();
    assert!(trades_seen > 20, "trades on the feed: {trades_seen}");
    assert!(fills > 40, "fills booked by bots: {fills}");
    let ratio = f64::from(two_sided) / f64::from(samples);
    assert!(ratio > 0.95, "two-sided {two_sided}/{samples}");
    // Sweeps thin one side briefly; makers refill within their refill delay.
    let deep_ratio = f64::from(deep) / f64::from(samples);
    assert!(deep_ratio > 0.8, "3+ levels per side {deep}/{samples}");
    assert!(commands > 500, "commands sent: {commands}");
    // Positions net out: every fill has a counterparty inside the swarm.
    let net: i64 = accounts.iter().map(|(_, s)| s.inventory).sum();
    assert_eq!(net, 0, "inventories net to zero: {accounts:?}");
    let whale = accounts.iter().find(|(n, _)| n == "whale").unwrap();
    assert!(
        whale.1.fills > 0,
        "the whale swept at least once: {whale:?}"
    );
    let makers_traded = accounts
        .iter()
        .filter(|(n, s)| n.starts_with("maker") && s.fills > 0)
        .count();
    assert!(makers_traded >= 2, "makers got filled: {accounts:?}");
    // The defaults leave the demo far inside every pre-trade risk limit (the
    // whale's sweeps included, with the band centred on the mid).
    for (name, s) in &accounts {
        for reason in [
            "max_order_size",
            "max_notional",
            "price_band",
            "position_limit",
        ] {
            assert!(
                !s.rejects_by_reason.contains_key(reason),
                "{name} hit {reason}: {s:?}"
            );
        }
    }
    assert!(
        after.bids.is_empty() && after.asks.is_empty(),
        "orders cancelled on disconnect: {after:?}"
    );
}

async fn axum_serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(signal)
    .await
    .unwrap();
}

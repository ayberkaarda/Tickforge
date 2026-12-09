//! Account binding against an in-process gateway: a bot keeps its account
//! key across reconnects and replaces one the gateway refuses.

use std::net::SocketAddr;
use std::time::Duration;

use bots::conn::{create_account, Reconnect};
use bots::rng::Rng;
use gateway::GatewayConfig;
use tokio_util::sync::CancellationToken;

async fn start_gateway() -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        gateway::serve(listener, GatewayConfig::default(), async move {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    (addr, stop)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_is_reused_and_a_refused_key_is_replaced() {
    let (addr, stop) = start_gateway().await;
    let base = format!("ws://{addr}");
    let shutdown = CancellationToken::new();
    let mut rng = Rng::new(1);

    // First connect creates an account.
    let mut key: Option<String> = None;
    let mut rc = Reconnect::default();
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        rc.connect_bound(&base, "/ws/bin", &mut key, "t", &shutdown, &mut rng),
    )
    .await
    .unwrap()
    .expect("connected");
    let first = key.clone().expect("account created");
    assert_eq!(first.len(), 64);
    conn.close().await;

    // A reconnect binds the same account again.
    let conn = rc
        .connect_bound(&base, "/ws/bin", &mut key, "t", &shutdown, &mut rng)
        .await
        .expect("reconnected");
    assert_eq!(
        key.as_deref(),
        Some(first.as_str()),
        "same account re-bound"
    );
    conn.close().await;

    // An unknown key (e.g. after a gateway restart) is replaced by a new account.
    let mut stale = Some("ab".repeat(32));
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        Reconnect::default().connect_bound(&base, "/ws/bin", &mut stale, "t", &shutdown, &mut rng),
    )
    .await
    .unwrap()
    .expect("connected with a fresh account");
    let fresh = stale.expect("new key");
    assert_ne!(fresh, "ab".repeat(32));
    assert_ne!(fresh, first);
    conn.close().await;

    // Plain account creation works and yields distinct keys.
    assert_ne!(create_account(&base).await.unwrap(), first);
    let _ = stop.send(());
}

//! Tickforge gateway binary.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use gateway::GatewayConfig;
use tracing_subscriber::EnvFilter;

const DEFAULT_PORT: u16 = 8080;

fn port_from_env() -> u16 {
    std::env::var("TICKFORGE_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Address to bind; loopback unless `TICKFORGE_BIND` says otherwise (the
/// container sets 0.0.0.0).
fn bind_from_env() -> IpAddr {
    match std::env::var("TICKFORGE_BIND") {
        Ok(v) => v.parse().unwrap_or_else(|_| {
            tracing::warn!(value = %v, "invalid TICKFORGE_BIND, using 127.0.0.1");
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        }),
        Err(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_current_span(true)
        .init();
}

/// Resolves on Ctrl-C, or on SIGTERM where available (container stop).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to listen for ctrl-c");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received, draining connections");
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    init_tracing();
    let addr = SocketAddr::new(bind_from_env(), port_from_env());
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "gateway listening");
    gateway::serve(listener, GatewayConfig::default(), shutdown_signal()).await
}

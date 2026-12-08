//! Tickforge bots binary: runs the swarm configured from the environment until
//! SIGTERM or Ctrl-C.

use bots::{Config, Swarm};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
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
    tracing::info!("shutdown signal received, stopping bots");
}

#[tokio::main]
async fn main() {
    init_tracing();
    let config = Config::from_env();
    let shutdown = CancellationToken::new();
    let swarm = Swarm::start(&config, shutdown.clone());
    shutdown_signal().await;
    swarm.stop().await;
    tracing::info!("bots stopped");
}

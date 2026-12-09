//! Tickforge gateway binary.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use std::time::Duration;

use engine::journal::JournalConfig;
use engine::IdleStrategy;
use gateway::GatewayConfig;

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

/// Production config with environment overrides.
fn config_from_env() -> GatewayConfig {
    let mut config = GatewayConfig::default();
    if let Some(ms) = std::env::var("TICKFORGE_BRIDGE_BUSY_POLL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        config.bridge_busy_poll = Duration::from_millis(ms);
    }
    // Engine idle strategy: `busy-spin`, or `park` / `park:<spin iterations>`
    // (the default is the engine's: spin, then park).
    if let Ok(v) = std::env::var("TICKFORGE_ENGINE_IDLE") {
        let v = v.trim();
        if v == "busy-spin" {
            config.engine.idle = IdleStrategy::BusySpin;
        } else if let Some(n) = v.strip_prefix("park:").and_then(|n| n.parse().ok()) {
            config.engine.idle = IdleStrategy::SpinThenPark { spin_iters: n };
        } else if !v.is_empty() && v != "park" {
            tracing::warn!(value = %v, "unknown TICKFORGE_ENGINE_IDLE, using the default");
        }
    }
    config.apply_risk_env(|k| std::env::var(k).ok());
    config.apply_origin_env(|k| std::env::var(k).ok());
    config.apply_transport_env(|k| std::env::var(k).ok());
    config.journal = journal_from_env();
    config
}

/// Journal settings: on when `TICKFORGE_JOURNAL_DIR` is set, tuned by
/// `TICKFORGE_JOURNAL_FSYNC_MS` and `TICKFORGE_JOURNAL_SNAPSHOT_EVERY`.
fn journal_from_env() -> Option<JournalConfig> {
    let dir = std::env::var("TICKFORGE_JOURNAL_DIR").ok()?;
    let dir = dir.trim();
    if dir.is_empty() {
        return None;
    }
    let mut journal = JournalConfig::new(dir);
    let num = |key: &str| -> Option<u64> {
        let raw = std::env::var(key).ok()?;
        let parsed = raw.trim().parse().ok();
        if parsed.is_none() {
            tracing::warn!(key, value = %raw, "invalid value, keeping the default");
        }
        parsed
    };
    if let Some(ms) = num("TICKFORGE_JOURNAL_FSYNC_MS") {
        journal.fsync_interval = Duration::from_millis(ms);
    }
    if let Some(n) = num("TICKFORGE_JOURNAL_SNAPSHOT_EVERY").filter(|&n| n > 0) {
        journal.snapshot_every = n;
    }
    Some(journal)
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

fn main() -> std::io::Result<()> {
    // Before the runtime: the OTLP HTTP client is blocking and must not be
    // created (or dropped) inside it.
    let telemetry = gateway::telemetry::init();
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let addr = SocketAddr::new(bind_from_env(), port_from_env());
            let listener = tokio::net::TcpListener::bind(addr).await?;
            let config = config_from_env();
            tracing::info!(
                %addr,
                bridge_busy_poll_ms = u64::try_from(config.bridge_busy_poll.as_millis()).unwrap_or(u64::MAX),
                risk = ?config.risk,
                default_stp = ?config.default_stp,
                journal = ?config.journal.as_ref().map(|j| j.dir.display().to_string()),
                "gateway listening"
            );
            gateway::serve(listener, config, shutdown_signal()).await
        });
    telemetry.shutdown();
    result
}

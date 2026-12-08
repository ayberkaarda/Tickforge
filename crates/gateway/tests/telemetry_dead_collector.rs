//! With OTLP export pointed at a collector that accepts connections but never
//! answers, order handling must not slow down and the exporters must shut
//! down in bounded time.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use common::start;
use gateway::protocol::{ReportKind, ServerMsg};
use gateway::GatewayConfig;
use serde_json::json;

/// Accepts connections and holds them open without ever replying.
fn black_hole() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let mut held = Vec::new();
        for conn in listener.incoming().flatten() {
            let mut c = conn.try_clone().unwrap();
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
            });
            held.push(conn);
        }
    });
    format!("http://{addr}")
}

#[test]
fn unresponsive_collector_does_not_stall_orders() {
    let endpoint = black_hole();
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint);
    std::env::set_var("TICKFORGE_TRACE_RATIO", "1.0");
    std::env::set_var("TICKFORGE_METRICS_INTERVAL_MS", "50");
    std::env::set_var("RUST_LOG", "warn");
    let telemetry = gateway::telemetry::init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let worst = runtime.block_on(async {
        let srv = start(GatewayConfig::default()).await;
        let mut ws = srv.ws("/ws").await;
        let mut worst = Duration::ZERO;
        // Enough orders to overflow the span queue (2048) several times.
        for cid in 1..=6_000u64 {
            let t = Instant::now();
            let side = if cid % 2 == 0 { "buy" } else { "sell" };
            ws.send_json(json!({
                "type": "new_order", "client_order_id": cid, "side": side,
                "order_type": "limit", "price": 90 + (cid % 3) as i64 * 10, "qty": 1
            }))
            .await;
            loop {
                match ws.recv().await {
                    ServerMsg::ExecReport(r)
                        if r.client_order_id == cid
                            && matches!(r.kind, ReportKind::Ack | ReportKind::Rejected) =>
                    {
                        break
                    }
                    _ => {}
                }
            }
            worst = worst.max(t.elapsed());
        }
        srv.stop().await;
        worst
    });
    drop(runtime);
    eprintln!("worst order round trip with a dead collector: {worst:?}");
    assert!(
        worst < Duration::from_secs(1),
        "an order waited {worst:?}: export blocks the hot path"
    );

    let t = Instant::now();
    telemetry.shutdown();
    let took = t.elapsed();
    eprintln!("telemetry shutdown with a dead collector took {took:?}");
    // docker compose gives the container 10 s after SIGTERM before SIGKILL.
    assert!(
        took < Duration::from_secs(10),
        "telemetry shutdown took {took:?}, longer than the container stop grace period"
    );
}

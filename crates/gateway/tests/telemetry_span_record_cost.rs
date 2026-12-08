//! Cost of closing an order span the way the bridge thread does (five
//! `record` calls, then drop) under a JSON log layer like the gateway's,
//! with no OTLP export. Prints the figure; asserts only a loose bound.

use std::time::{Duration, Instant};

use tracing::field::Empty;
use tracing_subscriber::layer::SubscriberExt;

fn order_cycle() {
    let span = tracing::info_span!(
        parent: None,
        "order",
        kind = "new",
        order_id = Empty,
        engine_seq = Empty,
        latency_us = Empty,
        inbox_us = Empty,
        engine_us = Empty,
    );
    span.record("order_id", 42u64);
    span.record("engine_seq", 7u64);
    span.record("latency_us", 35u64);
    span.record("inbox_us", 5u64);
    span.record("engine_us", 20u64);
    drop(span);
}

/// What the bridge does for an order whose trace is not sampled (or with
/// export off): the connection task hands it `Span::none()`.
fn unsampled_cycle() {
    let span = tracing::Span::none();
    if !span.is_disabled() {
        span.record("order_id", 42u64);
    }
    drop(span);
}

fn per_cycle(n: u32) -> Duration {
    per(n, order_cycle)
}

fn per(n: u32, f: fn()) -> Duration {
    let t = Instant::now();
    for _ in 0..n {
        f();
    }
    t.elapsed() / n
}

#[test]
fn closing_an_order_span_under_the_json_log_layer() {
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(std::io::sink),
    );
    let (with_layer, unsampled) = tracing::subscriber::with_default(subscriber, || {
        per_cycle(2_000);
        let recorded = per_cycle(20_000);
        per(2_000, unsampled_cycle);
        (recorded, per(20_000, unsampled_cycle))
    });
    let bare = tracing::subscriber::with_default(tracing_subscriber::registry(), || {
        per_cycle(2_000);
        per_cycle(20_000)
    });
    eprintln!(
        "order span cycle: json fmt layer {with_layer:?}, registry only {bare:?}, unsampled order on the bridge (Span::none) {unsampled:?}"
    );
    assert!(with_layer < Duration::from_millis(1));
    assert!(unsampled < Duration::from_micros(1), "{unsampled:?}");
}

//! Logs, traces and metrics.
//!
//! - Logs: JSON lines on stdout. A line written inside a traced span (a
//!   WebSocket session, a REST request, an order) starts with that trace's
//!   `trace_id`.
//! - Traces and metrics: exported over OTLP/HTTP when
//!   `OTEL_EXPORTER_OTLP_ENDPOINT` is set (for example
//!   `http://otel-collector:4318`). Export runs on the SDK's own threads; a
//!   missing or failing collector only loses telemetry, the gateway keeps
//!   serving.
//!
//! Metric names (OTel; Prometheus spells dots as underscores and adds unit and
//! `_total` suffixes) are listed in `docs/OBSERVABILITY.md`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::metrics::{Meter, ObservableCounter, ObservableGauge};
use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use tracing::{Event, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::filter::{EnvFilter, Targets};
use tracing_subscriber::fmt::format::{Format, Json, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::{LookupSpan, Registry};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::protocol::Reason;
use crate::stats::{CommandKind, Stats};
use crate::AppState;

/// Service name reported to the collector (overridable with `OTEL_SERVICE_NAME`).
pub const SERVICE_NAME: &str = "tickforge-gateway";

static OTEL_ENABLED: AtomicBool = AtomicBool::new(false);

/// Owns the exporters; flushes them on [`Telemetry::shutdown`].
#[derive(Debug, Default)]
pub struct Telemetry {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
}

impl Telemetry {
    /// Longest [`Telemetry::shutdown`] waits for the final flush.
    pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

    /// Flushes and stops the exporters, giving up after
    /// [`Telemetry::SHUTDOWN_TIMEOUT`] (a collector that accepts but never
    /// answers must not hold up the process past its stop grace period).
    /// Call outside the tokio runtime (the HTTP exporter is blocking).
    pub fn shutdown(self) {
        if self.tracer.is_none() && self.meter.is_none() {
            return;
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("otel-shutdown".into())
            .spawn(move || {
                if let Some(t) = self.tracer {
                    let _ = t.shutdown_with_timeout(Self::SHUTDOWN_TIMEOUT);
                }
                if let Some(m) = self.meter {
                    let _ = m.shutdown();
                }
                let _ = done_tx.send(());
            });
        if spawned.is_ok() && done_rx.recv_timeout(Self::SHUTDOWN_TIMEOUT).is_err() {
            // The flush thread is abandoned; the process exits without it.
            tracing::warn!("telemetry flush did not finish in time, dropping it");
        }
    }
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

/// Installs the global subscriber and, when `OTEL_EXPORTER_OTLP_ENDPOINT` is
/// set, the OTLP trace and metric pipelines. Call before starting the tokio
/// runtime: the blocking HTTP client must not be built inside it.
///
/// `RUST_LOG` filters the log lines (default `info`). `TICKFORGE_TRACE_RATIO`
/// (default 0.01) is the share of root traces kept;
/// `TICKFORGE_METRICS_INTERVAL_MS` (default 5000) the metric export period.
#[must_use]
pub fn init() -> Telemetry {
    let fmt = tracing_subscriber::fmt::layer()
        .json()
        .event_format(JsonWithTraceId(
            tracing_subscriber::fmt::format()
                .json()
                .with_current_span(true)
                .with_span_list(false),
        ))
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()));

    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let Some(endpoint) = endpoint else {
        tracing_subscriber::registry().with(fmt).init();
        tracing::info!("OTEL_EXPORTER_OTLP_ENDPOINT not set, telemetry export off");
        return Telemetry::default();
    };

    let resource = Resource::builder().with_service_name(SERVICE_NAME).build();
    let ratio = env_parse::<f64>("TICKFORGE_TRACE_RATIO")
        .unwrap_or(0.01)
        .clamp(0.0, 1.0);
    let interval =
        Duration::from_millis(env_parse("TICKFORGE_METRICS_INTERVAL_MS").unwrap_or(5_000));

    let tracer = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .map(|exporter| {
            SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                    ratio,
                ))))
                .with_resource(resource.clone())
                .build()
        });
    let meter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .build()
        .map(|exporter| {
            SdkMeterProvider::builder()
                .with_reader(
                    PeriodicReader::builder(exporter)
                        .with_interval(interval)
                        .build(),
                )
                .with_resource(resource)
                .build()
        });

    let mut telemetry = Telemetry::default();
    let otel_layer = match tracer {
        Ok(provider) => {
            let layer = tracing_opentelemetry::layer()
                .with_tracer(provider.tracer(SERVICE_NAME))
                .with_filter(Targets::new().with_target("gateway", tracing::Level::INFO));
            telemetry.tracer = Some(provider);
            OTEL_ENABLED.store(true, Ordering::Relaxed);
            Some(layer)
        }
        Err(_) => None,
    };
    tracing_subscriber::registry()
        .with(fmt)
        .with(otel_layer)
        .init();
    match meter {
        Ok(provider) => {
            opentelemetry::global::set_meter_provider(provider.clone());
            telemetry.meter = Some(provider);
        }
        Err(err) => tracing::warn!(error = %err, "metric exporter not started"),
    }
    tracing::info!(
        %endpoint,
        trace_ratio = ratio,
        metrics_interval_ms = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
        traces = telemetry.tracer.is_some(),
        "telemetry export on"
    );
    telemetry
}

/// The trace id of a span, attached for the log formatter.
#[derive(Debug, Clone)]
struct LogTraceId(String);

/// Starts `span`'s OTel span now (taking the sampling decision) and, when it
/// is sampled, attaches its trace id for the log formatter, so every trace id
/// in the logs can be found in Tempo. Returns whether it is sampled; always
/// false when trace export is off.
pub(crate) fn stamp(span: &Span) -> bool {
    if !OTEL_ENABLED.load(Ordering::Relaxed) || span.is_disabled() {
        return false;
    }
    let cx = span.context();
    let sc = cx.span().span_context().clone();
    if !sc.is_valid() || !sc.is_sampled() {
        return false;
    }
    let trace_id = LogTraceId(sc.trace_id().to_string());
    span.with_subscriber(|(id, dispatch)| {
        if let Some(registry) = dispatch.downcast_ref::<Registry>() {
            if let Some(data) = registry.span(id) {
                data.extensions_mut().insert(trace_id);
            }
        }
    });
    true
}

/// A root span for one order command, closed by the bridge when the engine
/// has answered. `rest` orders nest under their HTTP request span.
/// [`Span::none`] unless trace export is on and the trace is sampled.
pub(crate) fn order_span(kind: CommandKind, rest: bool) -> Span {
    use tracing::field::Empty;
    if !OTEL_ENABLED.load(Ordering::Relaxed) {
        return Span::none();
    }
    let span = if rest {
        tracing::info_span!(
            "order",
            kind = kind.as_str(),
            order_id = Empty,
            engine_seq = Empty,
            latency_us = Empty,
            inbox_us = Empty,
            engine_us = Empty,
        )
    } else {
        tracing::info_span!(
            parent: None,
            "order",
            kind = kind.as_str(),
            order_id = Empty,
            engine_seq = Empty,
            latency_us = Empty,
            inbox_us = Empty,
            engine_us = Empty,
        )
    };
    // Unsampled order spans are dropped here, on the connection's task, so
    // the bridge thread does no tracing work for them.
    if stamp(&span) {
        span
    } else {
        Span::none()
    }
}

/// JSON event format that puts the enclosing trace's `trace_id` first.
#[derive(Debug)]
struct JsonWithTraceId(Format<Json>);

impl<S, N> FormatEvent<S, N> for JsonWithTraceId
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let trace_id = ctx.event_scope().and_then(|scope| {
            scope
                .from_root()
                .find_map(|span| span.extensions().get::<LogTraceId>().cloned())
        });
        let Some(LogTraceId(trace_id)) = trace_id else {
            return self.0.format_event(ctx, writer, event);
        };
        let mut line = String::new();
        self.0.format_event(ctx, Writer::new(&mut line), event)?;
        match line.strip_prefix('{') {
            Some(rest) => write!(writer, "{{\"trace_id\":\"{trace_id}\",{rest}"),
            None => writer.write_str(&line),
        }
    }
}

/// Per-thread-group scheduler counters from `/proc` (Linux only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedCounters {
    /// Time spent running.
    pub run_ns: u64,
    /// Time spent runnable but waiting for a CPU.
    pub wait_ns: u64,
    /// Involuntary context switches (preemptions).
    pub preempted: u64,
}

/// Thread groups reported by [`thread_sched`].
pub const THREAD_GROUPS: [&str; 4] = ["engine", "bridge", "tokio", "other"];

/// Scheduler counters of this process's threads, summed per group
/// (indexed like [`THREAD_GROUPS`]). Zeros where `/proc` is unavailable.
#[must_use]
pub fn thread_sched() -> [SchedCounters; 4] {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut out = [SchedCounters::default(); 4];
    #[cfg(target_os = "linux")]
    {
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return out;
        };
        for task in tasks.flatten() {
            let dir = task.path();
            let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            let group = match comm.trim() {
                c if c.starts_with("tickforge-engin") => 0,
                c if c.starts_with("tickforge-bridg") => 1,
                c if c.starts_with("tokio") => 2,
                _ => 3,
            };
            let sched = std::fs::read_to_string(dir.join("schedstat")).unwrap_or_default();
            let mut fields = sched
                .split_whitespace()
                .map(|f| f.parse::<u64>().unwrap_or(0));
            let run = fields.next().unwrap_or(0);
            let wait = fields.next().unwrap_or(0);
            let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
            let preempted = status
                .lines()
                .find_map(|l| l.strip_prefix("nonvoluntary_ctxt_switches:"))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let c = &mut out[group];
            c.run_ns += run;
            c.wait_ns += wait;
            c.preempted += preempted;
        }
    }
    out
}

/// Logs a latency breakdown of the last `period` (total and per stage) and how
/// long each thread group waited for a CPU, until `stop` fires.
pub(crate) async fn latency_log(
    stats: Arc<Stats>,
    period: Duration,
    stop: tokio_util::sync::CancellationToken,
) {
    let mut ticker = tokio::time::interval(period);
    ticker.tick().await;
    let mut last = thread_sched();
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let w = stats.take_window();
        let now = thread_sched();
        let prev = std::mem::replace(&mut last, now);
        let wait_us = |g: usize| now[g].wait_ns.saturating_sub(prev[g].wait_ns) / 1000;
        let preempted = |g: usize| now[g].preempted.saturating_sub(prev[g].preempted);
        if w.total.count == 0 {
            continue;
        }
        let [inbox, bridge, engine] = w.stages;
        tracing::info!(
            target: "gateway::latency",
            count = w.total.count,
            p50_us = w.total.p50_us,
            p99_us = w.total.p99_us,
            p999_us = w.total.p999_us,
            max_us = w.total.max_us,
            inbox_p50_us = inbox.p50_us,
            inbox_p99_us = inbox.p99_us,
            inbox_max_us = inbox.max_us,
            bridge_p99_us = bridge.p99_us,
            bridge_max_us = bridge.max_us,
            engine_p50_us = engine.p50_us,
            engine_p99_us = engine.p99_us,
            engine_max_us = engine.max_us,
            engine_thread_cpu_wait_us = wait_us(0),
            bridge_thread_cpu_wait_us = wait_us(1),
            tokio_threads_cpu_wait_us = wait_us(2),
            engine_thread_preempted = preempted(0),
            bridge_thread_preempted = preempted(1),
            tokio_threads_preempted = preempted(2),
            bridge_work_max_us = w.bridge.work.0,
            bridge_work_over_1ms = w.bridge.work.1,
            bridge_gap_max_us = w.bridge.gap.0,
            bridge_gap_over_1ms = w.bridge.gap.1,
            md_publish_max_us = w.bridge.md_publish.0,
            record_max_us = w.bridge.record.0,
            "latency window"
        );
    }
}

/// Observable instruments; dropping them stops nothing, but they are kept
/// with the gateway for clarity.
pub(crate) struct Metrics {
    _counters: Vec<ObservableCounter<u64>>,
    _f_counters: Vec<ObservableCounter<f64>>,
    _gauges: Vec<ObservableGauge<u64>>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

fn meter() -> Meter {
    opentelemetry::global::meter("tickforge-gateway")
}

/// Registers the golden metrics. Without a meter provider these are no-ops.
pub(crate) fn register_metrics(state: &AppState) -> Metrics {
    let meter = meter();
    let mut counters = Vec::new();
    let mut gauges = Vec::new();

    let stats = state.stats.clone();
    let kinds = CommandKind::ALL.map(|k| (k, [KeyValue::new("kind", k.as_str())]));
    counters.push(
        meter
            .u64_observable_counter("tickforge.orders")
            .with_description("Commands handed to the engine (rate = orders/s)")
            .with_unit("{command}")
            .with_callback(move |o| {
                for (k, attrs) in &kinds {
                    o.observe(stats.commands(*k), attrs);
                }
            })
            .build(),
    );

    let stats = state.stats.clone();
    let reasons = Reason::ALL.map(|r| (r, [KeyValue::new("reason", r.as_str())]));
    counters.push(
        meter
            .u64_observable_counter("tickforge.rejects")
            .with_description("Rejected requests by reason (gateway and engine)")
            .with_unit("{request}")
            .with_callback(move |o| {
                for (r, attrs) in &reasons {
                    if !matches!(r, Reason::UserRequested | Reason::NoLiquidity) {
                        o.observe(stats.rejects(*r), attrs);
                    }
                }
            })
            .build(),
    );

    let md = state.md.clone();
    let sides = [
        [KeyValue::new("side", "bid")],
        [KeyValue::new("side", "ask")],
    ];
    let side_attrs = sides.clone();
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.book.levels")
            .with_description("Price levels per side of the L2 book")
            .with_unit("{level}")
            .with_callback(move |o| {
                let (bids, asks) = md.depth();
                o.observe(bids.0 as u64, &side_attrs[0]);
                o.observe(asks.0 as u64, &side_attrs[1]);
            })
            .build(),
    );
    let md = state.md.clone();
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.book.quantity")
            .with_description("Open quantity per side of the L2 book")
            .with_unit("{lot}")
            .with_callback(move |o| {
                let (bids, asks) = md.depth();
                o.observe(u64::try_from(bids.1).unwrap_or(0), &sides[0]);
                o.observe(u64::try_from(asks.1).unwrap_or(0), &sides[1]);
            })
            .build(),
    );

    let stats = state.stats.clone();
    let queue = state.bridge.clone();
    let rings = ["inbound", "outbound", "command_queue"].map(|r| [KeyValue::new("ring", r)]);
    let ring_attrs = rings.clone();
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.ring.occupancy")
            .with_description(
                "Peak slots in use since the previous export (inbound and outbound \
                 engine rings), current bridge command queue",
            )
            .with_unit("{slot}")
            .with_callback(move |o| {
                let (inbound, outbound) = stats.take_ring_peaks();
                let queued = queue.max_capacity() - queue.capacity();
                o.observe(inbound as u64, &ring_attrs[0]);
                o.observe(outbound as u64, &ring_attrs[1]);
                o.observe(queued as u64, &ring_attrs[2]);
            })
            .build(),
    );
    let caps = [
        state.config.engine.inbound_capacity.next_power_of_two(),
        state.config.engine.outbound_capacity.next_power_of_two(),
        state.config.command_queue.max(1),
    ];
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.ring.capacity")
            .with_description("Slots of each ring / queue")
            .with_unit("{slot}")
            .with_callback(move |o| {
                for (cap, attrs) in caps.iter().zip(&rings) {
                    o.observe(*cap as u64, attrs);
                }
            })
            .build(),
    );

    let stats = state.stats.clone();
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.connections")
            .with_description("Open WebSocket connections")
            .with_unit("{connection}")
            .with_callback(move |o| {
                o.observe(stats.connections.load(Ordering::Relaxed) as u64, &[]);
            })
            .build(),
    );
    let stats = state.stats.clone();
    gauges.push(
        meter
            .u64_observable_gauge("tickforge.md.subscribers")
            .with_description("Market-data subscriptions")
            .with_unit("{subscriber}")
            .with_callback(move |o| {
                o.observe(stats.md_subscribers.load(Ordering::Relaxed) as u64, &[]);
            })
            .build(),
    );

    let groups = THREAD_GROUPS.map(|g| [KeyValue::new("thread", g)]);
    let f_counters = vec![meter
        .f64_observable_counter("tickforge.thread.cpu_wait")
        .with_description("Time threads were runnable but waiting for a CPU (Linux schedstat)")
        .with_unit("s")
        .with_callback(move |o| {
            for (c, attrs) in thread_sched().iter().zip(&groups) {
                o.observe(c.wait_ns as f64 / 1e9, attrs);
            }
        })
        .build()];

    Metrics {
        _counters: counters,
        _f_counters: f_counters,
        _gauges: gauges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn log_lines_inside_a_traced_span_start_with_its_trace_id() {
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .build();
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .event_format(JsonWithTraceId(
                        tracing_subscriber::fmt::format()
                            .json()
                            .with_current_span(true),
                    ))
                    .with_writer(move || writer.clone()),
            )
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        OTEL_ENABLED.store(true, Ordering::Relaxed);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("outside");
            let span = order_span(CommandKind::New, false);
            let trace_id = span.context().span().span_context().trace_id().to_string();
            span.in_scope(|| tracing::info!("inside"));
            let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 2, "{text}");
            assert!(!lines[0].contains("trace_id"), "{}", lines[0]);
            assert!(
                lines[1].starts_with(&format!("{{\"trace_id\":\"{trace_id}\",")),
                "{}",
                lines[1]
            );
            let parsed: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
            assert_eq!(parsed["fields"]["message"], "inside");
        });
    }
}

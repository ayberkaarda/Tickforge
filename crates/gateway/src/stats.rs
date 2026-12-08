//! Counters, the gateway round-trip latency histogram and its stage breakdown.
//!
//! Latency is measured per command from t0, stamped when the gateway accepts
//! it (validated, about to be queued for the bridge), to t1, when the bridge has
//! received the last engine event the command produced. It therefore covers the
//! command queue, the inbound ring, matching, the outbound ring and the bridge's
//! event handling, but not the client's socket or the report's trip back.
//!
//! Every sample is also split into stages (see [`Stage`]) so a slow tail can
//! be attributed to the hand-off into the bridge thread or to the engine round
//! trip.
//!
//! Coordinated omission: t0 is taken when the gateway reads the request, so a
//! gateway stall delays the reading of later requests instead of showing up as
//! their latency. A closed-loop client (one that waits for its reply before
//! sending again) hides stalls the same way. These numbers are service time
//! under the offered load, not response time to an open-loop arrival schedule;
//! the P5 load harness stamps intended send times to correct for this.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use opentelemetry::metrics::Histogram as OtelHistogram;
use opentelemetry::KeyValue;

use crate::protocol::{LatencyStats, Reason};

/// Where a command spent its time between t0 and t1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// t0 to the bridge thread taking the command off its queue: the tokio
    /// task to bridge thread hand-off, including waking a parked bridge.
    Inbox,
    /// Bridge dequeue to the push onto the inbound ring (ownership checks,
    /// id assignment, waiting in the backlog while the ring is full).
    Bridge,
    /// Inbound ring push to the arrival of the command's last event at the
    /// bridge: engine pick-up, matching, outbound ring and bridge polling.
    Engine,
}

impl Stage {
    /// Every stage, in pipeline order.
    pub const ALL: [Stage; 3] = [Stage::Inbox, Stage::Bridge, Stage::Engine];

    /// Metric attribute / log field value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage::Inbox => "inbox",
            Stage::Bridge => "bridge",
            Stage::Engine => "engine",
        }
    }
}

/// One completed command.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    pub total: Duration,
    /// Indexed like [`Stage::ALL`].
    pub stages: [Duration; 3],
}

/// The kind of command handed to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    New,
    Cancel,
    Amend,
}

impl CommandKind {
    pub(crate) const fn of(request: &crate::config::Request) -> Self {
        match request {
            crate::config::Request::New { .. } => CommandKind::New,
            crate::config::Request::Cancel { .. } => CommandKind::Cancel,
            crate::config::Request::Amend { .. } => CommandKind::Amend,
        }
    }

    /// Every kind.
    pub const ALL: [CommandKind; 3] = [CommandKind::New, CommandKind::Cancel, CommandKind::Amend];

    /// Metric attribute value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            CommandKind::New => "new",
            CommandKind::Cancel => "cancel",
            CommandKind::Amend => "amend",
        }
    }
}

/// Where the bridge thread itself spent time (stall detector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeTimer {
    /// One pass of the bridge loop's work (inbox, rings, reports, market data).
    Work,
    /// Between two passes while the bridge is polling (spin/yield): long gaps
    /// here mean the thread was not running although it wanted to.
    Gap,
    /// Applying and broadcasting one market-data batch (includes the md lock).
    MdPublish,
    /// Recording a batch of latency samples (includes the histogram locks).
    Record,
}

const BRIDGE_TIMERS: usize = 4;

/// Bridge timers of one window: (max, count over 1 ms), in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BridgeTimes {
    pub work: (u64, u64),
    pub gap: (u64, u64),
    pub md_publish: (u64, u64),
    pub record: (u64, u64),
}

/// Percentiles of one window, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowStats {
    pub total: LatencyStats,
    /// Indexed like [`Stage::ALL`].
    pub stages: [LatencyStats; 3],
    pub bridge: BridgeTimes,
}

#[derive(Debug)]
struct Histograms {
    total: Histogram<u64>,
    stages: [Histogram<u64>; 3],
}

impl Histograms {
    fn new() -> Self {
        let h =
            || Histogram::new_with_bounds(1, Stats::MAX_NANOS, 3).expect("valid histogram bounds");
        Self {
            total: h(),
            stages: [h(), h(), h()],
        }
    }

    fn record(&mut self, s: &Sample) {
        let rec = |h: &mut Histogram<u64>, d: Duration| {
            let nanos = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
            h.saturating_record(nanos.clamp(1, Stats::MAX_NANOS));
        };
        rec(&mut self.total, s.total);
        for (h, d) in self.stages.iter_mut().zip(s.stages) {
            rec(h, d);
        }
    }
}

fn percentiles(h: &Histogram<u64>) -> LatencyStats {
    let us = |nanos: u64| nanos as f64 / 1000.0;
    LatencyStats {
        count: h.len(),
        p50_us: us(h.value_at_quantile(0.50)),
        p99_us: us(h.value_at_quantile(0.99)),
        p999_us: us(h.value_at_quantile(0.999)),
        max_us: us(h.max()),
    }
}

/// OpenTelemetry histograms fed alongside the HDR ones (no-ops without a
/// meter provider).
#[derive(Debug)]
struct OtelLatency {
    total: OtelHistogram<f64>,
    stages: OtelHistogram<f64>,
    stage_attrs: [[KeyValue; 1]; 3],
}

impl OtelLatency {
    fn new() -> Self {
        let meter = opentelemetry::global::meter("tickforge-gateway");
        // Microsecond buckets from a few us (an idle engine round trip) to
        // tens of milliseconds (scheduler stalls).
        let buckets = vec![
            5.0, 10.0, 20.0, 30.0, 50.0, 75.0, 100.0, 150.0, 250.0, 500.0, 1_000.0, 2_500.0,
            5_000.0, 10_000.0, 25_000.0, 50_000.0, 100_000.0,
        ];
        Self {
            total: meter
                .f64_histogram("tickforge.match.latency")
                .with_unit("us")
                .with_description("Gateway round trip t0 (accept) to t1 (last engine event)")
                .with_boundaries(buckets.clone())
                .build(),
            stages: meter
                .f64_histogram("tickforge.match.stage_latency")
                .with_unit("us")
                .with_description("Match latency split by pipeline stage")
                .with_boundaries(buckets)
                .build(),
            stage_attrs: Stage::ALL.map(|s| [KeyValue::new("stage", s.as_str())]),
        }
    }

    fn record(&self, s: &Sample) {
        let us = |d: Duration| d.as_secs_f64() * 1e6;
        self.total.record(us(s.total), &[]);
        for (attrs, d) in self.stage_attrs.iter().zip(s.stages) {
            self.stages.record(us(d), attrs);
        }
    }
}

/// Length of the rolling window behind `/stats` `latency_window`.
pub const ROLLING_WINDOW: Duration = Duration::from_secs(10);

/// Two histograms swapped every [`ROLLING_WINDOW`]: `current` fills while
/// `last` holds the most recent completed window.
#[derive(Debug)]
struct Rolling {
    current: Histogram<u64>,
    last: Histogram<u64>,
    /// Start of `current`'s window.
    started: Instant,
}

impl Rolling {
    fn new() -> Self {
        let h =
            || Histogram::new_with_bounds(1, Stats::MAX_NANOS, 3).expect("valid histogram bounds");
        Self {
            current: h(),
            last: h(),
            started: Instant::now(),
        }
    }

    /// Moves to the window containing `now`.
    fn rotate(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed < ROLLING_WINDOW {
            return;
        }
        if elapsed < 2 * ROLLING_WINDOW {
            std::mem::swap(&mut self.current, &mut self.last);
            self.started += ROLLING_WINDOW;
        } else {
            // Idle for more than a whole window: the last window was empty.
            self.last.reset();
            self.started = now;
        }
        self.current.reset();
    }
}

fn new_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, Stats::MAX_NANOS, 3).expect("valid histogram bounds")
}

/// Reader-side latency histograms (see [`Stats::refresh`]).
#[derive(Debug)]
struct Totals {
    /// Swapped with the bridge's `delta`; empty between refreshes.
    spare: Histogram<u64>,
    cumulative: Histogram<u64>,
    rolling: Rolling,
}

/// Shared counters; the bridge writes, `/stats`, the metric callbacks and the
/// latency log read.
#[derive(Debug)]
pub struct Stats {
    /// Totals recorded by the bridge since the last [`Stats::refresh`]. The
    /// only histogram the bridge locks for the `/stats` figures; readers take
    /// it out with an O(1) swap.
    delta: Mutex<Histogram<u64>>,
    /// Cumulative and rolling histograms, merged from `delta` by readers
    /// outside the bridge's lock.
    totals: Mutex<Totals>,
    /// Since the last [`Stats::take_window`].
    window: Mutex<Histograms>,
    otel: OtelLatency,
    commands: AtomicU64,
    by_kind: [AtomicU64; 3],
    rejects: [AtomicU64; Reason::ALL.len()],
    rate_milli: AtomicU64,
    /// Highest inbound-ring occupancy seen since the last read.
    inbound_peak: AtomicUsize,
    /// Highest outbound-ring occupancy seen by the bridge since the last read.
    outbound_peak: AtomicUsize,
    /// Per [`BridgeTimer`]: max nanos and count over 1 ms in this window.
    bridge_max: [AtomicU64; BRIDGE_TIMERS],
    bridge_slow: [AtomicU64; BRIDGE_TIMERS],
    pub(crate) connections: AtomicUsize,
    pub(crate) md_subscribers: AtomicUsize,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    /// Highest trackable latency; larger samples are clamped.
    const MAX_NANOS: u64 = 60_000_000_000;

    #[must_use]
    pub fn new() -> Self {
        Self {
            delta: Mutex::new(new_histogram()),
            totals: Mutex::new(Totals {
                spare: new_histogram(),
                cumulative: new_histogram(),
                rolling: Rolling::new(),
            }),
            window: Mutex::new(Histograms::new()),
            otel: OtelLatency::new(),
            commands: AtomicU64::new(0),
            by_kind: Default::default(),
            rejects: Default::default(),
            rate_milli: AtomicU64::new(0),
            inbound_peak: AtomicUsize::new(0),
            outbound_peak: AtomicUsize::new(0),
            bridge_max: Default::default(),
            bridge_slow: Default::default(),
            connections: AtomicUsize::new(0),
            md_subscribers: AtomicUsize::new(0),
        }
    }

    /// Counts a command handed to the engine.
    pub(crate) fn command_sent(&self, kind: CommandKind) {
        self.commands.fetch_add(1, Ordering::Relaxed);
        self.by_kind[kind as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a rejected request (gateway-local or engine).
    pub(crate) fn reject(&self, reason: Reason) {
        self.rejects[reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Rejects so far for `reason`.
    #[must_use]
    pub fn rejects(&self, reason: Reason) -> u64 {
        self.rejects[reason as usize].load(Ordering::Relaxed)
    }

    /// Commands of `kind` handed to the engine so far.
    #[must_use]
    pub fn commands(&self, kind: CommandKind) -> u64 {
        self.by_kind[kind as usize].load(Ordering::Relaxed)
    }

    /// Records one bridge timing (see [`BridgeTimer`]).
    pub(crate) fn bridge_time(&self, timer: BridgeTimer, d: Duration) {
        let nanos = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.bridge_max[timer as usize].fetch_max(nanos, Ordering::Relaxed);
        if nanos > 1_000_000 {
            self.bridge_slow[timer as usize].fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn inbound_occupancy(&self, n: usize) {
        self.inbound_peak.fetch_max(n, Ordering::Relaxed);
    }

    pub(crate) fn outbound_occupancy(&self, n: usize) {
        self.outbound_peak.fetch_max(n, Ordering::Relaxed);
    }

    /// (inbound, outbound) peaks since the previous call, which resets them.
    pub(crate) fn take_ring_peaks(&self) -> (usize, usize) {
        (
            self.inbound_peak.swap(0, Ordering::Relaxed),
            self.outbound_peak.swap(0, Ordering::Relaxed),
        )
    }

    /// Records completed commands. Each lock is taken once per batch.
    pub(crate) fn record(&self, samples: &[Sample]) {
        if samples.is_empty() {
            return;
        }
        {
            let mut h = self.delta.lock().unwrap_or_else(PoisonError::into_inner);
            for s in samples {
                let nanos = u64::try_from(s.total.as_nanos()).unwrap_or(u64::MAX);
                h.saturating_record(nanos.clamp(1, Self::MAX_NANOS));
            }
        }
        {
            let mut w = self.window.lock().unwrap_or_else(PoisonError::into_inner);
            for s in samples {
                w.record(s);
            }
        }
        for s in samples {
            self.otel.record(s);
        }
    }

    #[must_use]
    pub fn commands_total(&self) -> u64 {
        self.commands.load(Ordering::Relaxed)
    }

    /// Commands per second over the last sampling window.
    #[must_use]
    pub fn orders_per_sec(&self) -> f64 {
        self.rate_milli.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// Moves what the bridge recorded since the last call into the
    /// cumulative and rolling histograms. The bridge's lock is held only for
    /// a swap of two histograms; merging happens under `totals`.
    fn refresh(&self) -> std::sync::MutexGuard<'_, Totals> {
        let mut guard = self.totals.lock().unwrap_or_else(PoisonError::into_inner);
        let t = &mut *guard;
        std::mem::swap(
            &mut *self.delta.lock().unwrap_or_else(PoisonError::into_inner),
            &mut t.spare,
        );
        t.rolling.rotate(Instant::now());
        if !t.spare.is_empty() {
            // Same bounds on both sides, so `add` cannot fail.
            let _ = t.cumulative.add(&t.spare);
            let _ = t.rolling.current.add(&t.spare);
            t.spare.reset();
        }
        guard
    }

    /// Percentiles since start, in microseconds.
    #[must_use]
    pub fn latency(&self) -> LatencyStats {
        percentiles(&self.refresh().cumulative)
    }

    /// Percentiles of the most recent completed [`ROLLING_WINDOW`], in
    /// microseconds.
    #[must_use]
    pub fn latency_window(&self) -> LatencyStats {
        percentiles(&self.refresh().rolling.last)
    }

    /// Cumulative and rolling-window percentiles from one refresh.
    #[must_use]
    pub fn latency_both(&self) -> (LatencyStats, LatencyStats) {
        let t = self.refresh();
        (percentiles(&t.cumulative), percentiles(&t.rolling.last))
    }

    /// Percentiles of the samples recorded since the previous call (total
    /// and per stage), then starts a new window.
    pub fn take_window(&self) -> WindowStats {
        let fresh = Histograms::new();
        let w = std::mem::replace(
            &mut *self.window.lock().unwrap_or_else(PoisonError::into_inner),
            fresh,
        );
        let timer = |t: BridgeTimer| {
            (
                self.bridge_max[t as usize].swap(0, Ordering::Relaxed) / 1000,
                self.bridge_slow[t as usize].swap(0, Ordering::Relaxed),
            )
        };
        WindowStats {
            bridge: BridgeTimes {
                work: timer(BridgeTimer::Work),
                gap: timer(BridgeTimer::Gap),
                md_publish: timer(BridgeTimer::MdPublish),
                record: timer(BridgeTimer::Record),
            },
            total: percentiles(&w.total),
            stages: [
                percentiles(&w.stages[0]),
                percentiles(&w.stages[1]),
                percentiles(&w.stages[2]),
            ],
        }
    }

    /// Updates the orders/s figure every `period` until `stop` fires.
    pub(crate) async fn sample_rate(
        &self,
        period: Duration,
        stop: tokio_util::sync::CancellationToken,
    ) {
        let mut ticker = tokio::time::interval(period);
        let mut last = (Instant::now(), self.commands_total());
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = ticker.tick() => {}
            }
            let now = (Instant::now(), self.commands_total());
            let secs = now.0.duration_since(last.0).as_secs_f64();
            if secs > 0.0 {
                let rate = (now.1 - last.1) as f64 / secs;
                self.rate_milli
                    .store((rate * 1000.0) as u64, Ordering::Relaxed);
            }
            last = now;
            // Feed the rolling window even when nobody reads `/stats`.
            drop(self.refresh());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(us: u64) -> Sample {
        let d = Duration::from_micros(us);
        Sample {
            total: d,
            stages: [d / 4, d / 4, d / 2],
        }
    }

    #[test]
    fn percentiles_are_reported_in_microseconds() {
        let s = Stats::new();
        let samples: Vec<_> = (1..=1000).map(sample).collect();
        s.record(&samples);
        let l = s.latency();
        assert_eq!(l.count, 1000);
        assert!((l.p50_us - 500.0).abs() < 2.0, "{l:?}");
        assert!((l.max_us - 1000.0).abs() < 2.0, "{l:?}");
        assert!(l.p50_us <= l.p99_us && l.p99_us <= l.p999_us && l.p999_us <= l.max_us);
    }

    #[test]
    fn windows_split_stages_and_reset() {
        let s = Stats::new();
        s.record(&[sample(1000), sample(1000)]);
        let w = s.take_window();
        assert_eq!(w.total.count, 2);
        assert!((w.stages[2].p50_us - 500.0).abs() < 2.0, "{w:?}");
        assert!((w.stages[0].p50_us - 250.0).abs() < 2.0, "{w:?}");
        assert_eq!(s.take_window().total.count, 0);
        // The cumulative histogram is unaffected by windows.
        assert_eq!(s.latency().count, 2);
    }

    #[test]
    fn rolling_window_reports_the_last_completed_window() {
        let mut r = Rolling::new();
        let t0 = r.started;
        r.current.record(5).unwrap();
        r.rotate(t0 + ROLLING_WINDOW / 2);
        assert_eq!((r.current.len(), r.last.len()), (1, 0));
        r.rotate(t0 + ROLLING_WINDOW);
        assert_eq!((r.current.len(), r.last.len()), (0, 1));
        r.current.record(7).unwrap();
        r.current.record(9).unwrap();
        r.rotate(t0 + 2 * ROLLING_WINDOW + ROLLING_WINDOW / 3);
        assert_eq!((r.current.len(), r.last.len()), (0, 2));
        // Idle for longer than a window: nothing is reported.
        r.rotate(t0 + 10 * ROLLING_WINDOW);
        assert_eq!((r.current.len(), r.last.len()), (0, 0));
    }

    #[test]
    fn rejects_are_counted_per_reason() {
        let s = Stats::new();
        s.reject(Reason::Overloaded);
        s.reject(Reason::Overloaded);
        s.reject(Reason::InvalidQty);
        assert_eq!(s.rejects(Reason::Overloaded), 2);
        assert_eq!(s.rejects(Reason::InvalidQty), 1);
        assert_eq!(s.rejects(Reason::DuplicateId), 0);
    }
}

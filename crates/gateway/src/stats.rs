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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use engine::journal::JournalStatus;
use hdrhistogram::Histogram;
use opentelemetry::metrics::Histogram as OtelHistogram;
use opentelemetry::KeyValue;

use crate::protocol::{
    LatencyBucket, LatencyHistogram, LatencyLab, LatencyPoint, LatencyRank, LatencyStats, Reason,
    RingOccupancy, Rings, LATENCY_BUCKETS_PER_OCTAVE, LATENCY_SERIES_LEN,
};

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

/// Index of the log2 bucket holding `nanos` ([`LATENCY_BUCKETS_PER_OCTAVE`]
/// per doubling, bucket 0 starting at 1 ns).
fn bucket_index(nanos: u64) -> u32 {
    let per = f64::from(LATENCY_BUCKETS_PER_OCTAVE);
    // Values are at least 1, so the log is non-negative; the cast truncates.
    ((nanos.max(1) as f64).log2() * per + 1e-9).floor() as u32
}

fn bucket_edge_us(index: u32) -> f64 {
    2f64.powf(f64::from(index) / f64::from(LATENCY_BUCKETS_PER_OCTAVE)) / 1000.0
}

/// Ranks of the percentile ladder: label and quantile.
const LADDER: [(&str, f64); 6] = [
    ("p50", 0.50),
    ("p90", 0.90),
    ("p99", 0.99),
    ("p99.9", 0.999),
    ("p99.99", 0.9999),
    ("max", 1.0),
];

/// Log2 buckets and the percentile ladder of `h`.
fn histogram(h: &Histogram<u64>) -> LatencyHistogram {
    let us = |nanos: u64| nanos as f64 / 1000.0;
    let mut buckets: Vec<LatencyBucket> = Vec::new();
    for v in h.iter_recorded() {
        let index = bucket_index(h.highest_equivalent(v.value_iterated_to()));
        match buckets.last_mut() {
            Some(b) if b.index == index => b.count += v.count_at_value(),
            _ => buckets.push(LatencyBucket {
                index,
                lo_us: bucket_edge_us(index),
                hi_us: bucket_edge_us(index + 1),
                count: v.count_at_value(),
            }),
        }
    }
    let count = h.len();
    let ladder = if count == 0 {
        Vec::new()
    } else {
        LADDER
            .iter()
            .map(|&(label, quantile)| {
                let nanos = if quantile >= 1.0 {
                    h.max()
                } else {
                    h.value_at_quantile(quantile)
                };
                let at_or_below = h.count_between(0, nanos);
                LatencyRank {
                    label: label.to_owned(),
                    quantile,
                    us: us(nanos),
                    slower: count.saturating_sub(at_or_below),
                }
            })
            .collect()
    };
    LatencyHistogram {
        count,
        min_us: if count == 0 { 0.0 } else { us(h.min()) },
        mean_us: if count == 0 { 0.0 } else { h.mean() / 1000.0 },
        buckets,
        ladder,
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
    /// Number of `current`'s window since start (the first is 1), so `last`
    /// is window `index - 1`.
    index: u64,
}

impl Rolling {
    fn new() -> Self {
        let h =
            || Histogram::new_with_bounds(1, Stats::MAX_NANOS, 3).expect("valid histogram bounds");
        Self {
            current: h(),
            last: h(),
            started: Instant::now(),
            index: 1,
        }
    }

    /// Number of the window `last` holds: 0 before the first one completed,
    /// then one more per window, skipped (idle) windows included.
    fn last_index(&self) -> u64 {
        self.index - 1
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
            self.index += 1;
        } else {
            // Idle for more than a whole window: the last window was empty.
            // Skip whole windows only, so boundaries stay on the grid.
            self.last.reset();
            let window = ROLLING_WINDOW.as_nanos();
            let into = u64::try_from(elapsed.as_nanos() % window).expect("less than one window");
            self.started = now - Duration::from_nanos(into);
            let windows = elapsed.as_nanos() / window;
            self.index = self
                .index
                .saturating_add(u64::try_from(windows).unwrap_or(u64::MAX));
        }
        self.current.reset();
    }
}

/// Wall time in milliseconds since the Unix epoch.
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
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
    /// Since the last per-second tick of [`Stats::sample_rate`].
    second: Histogram<u64>,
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
    /// Per-second latency percentiles for the latency lab, oldest first.
    series: Mutex<VecDeque<LatencyPoint>>,
    /// (inbound, outbound) ring peaks: since the last tick, over the last
    /// whole second, and since start.
    ring_second: [AtomicUsize; 2],
    ring_last_second: [AtomicUsize; 2],
    ring_high_water: [AtomicUsize; 2],
    /// Highest inbound-ring occupancy seen since the last read.
    inbound_peak: AtomicUsize,
    /// Highest outbound-ring occupancy seen by the bridge since the last read.
    outbound_peak: AtomicUsize,
    /// Per [`BridgeTimer`]: max nanos and count over 1 ms in this window.
    bridge_max: [AtomicU64; BRIDGE_TIMERS],
    bridge_slow: [AtomicU64; BRIDGE_TIMERS],
    pub(crate) connections: AtomicUsize,
    pub(crate) md_subscribers: AtomicUsize,
    /// The input journal's progress, when the engine is journaled.
    journal: OnceLock<Arc<JournalStatus>>,
    /// Wall time this process started counting, ms since the Unix epoch.
    started_ms: u64,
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
                second: new_histogram(),
            }),
            series: Mutex::new(VecDeque::with_capacity(LATENCY_SERIES_LEN)),
            ring_second: Default::default(),
            ring_last_second: Default::default(),
            ring_high_water: Default::default(),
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
            journal: OnceLock::new(),
            started_ms: unix_ms(),
        }
    }

    /// Reports the progress of the engine's input journal in `/stats`.
    pub(crate) fn set_journal(&self, status: Arc<JournalStatus>) {
        let _ = self.journal.set(status);
    }

    /// Last command the journal handed to the OS, `None` without a journal.
    #[must_use]
    pub fn journal_written_seq(&self) -> Option<u64> {
        self.journal.get().map(|j| j.written_seq())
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
        self.ring_second[0].fetch_max(n, Ordering::Relaxed);
        self.ring_high_water[0].fetch_max(n, Ordering::Relaxed);
    }

    pub(crate) fn outbound_occupancy(&self, n: usize) {
        self.outbound_peak.fetch_max(n, Ordering::Relaxed);
        self.ring_second[1].fetch_max(n, Ordering::Relaxed);
        self.ring_high_water[1].fetch_max(n, Ordering::Relaxed);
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
            let _ = t.second.add(&t.spare);
            t.spare.reset();
        }
        guard
    }

    /// Ends the current second: its percentiles join the series and its ring
    /// peaks become the "last second" figures.
    fn close_second(&self) {
        let point = {
            let mut t = self.refresh();
            let p = percentiles(&t.second);
            t.second.reset();
            let t_ms = unix_ms();
            LatencyPoint {
                t_ms,
                count: p.count,
                p50_us: p.p50_us,
                p99_us: p.p99_us,
                p999_us: p.p999_us,
                max_us: p.max_us,
            }
        };
        {
            let mut series = self.series.lock().unwrap_or_else(PoisonError::into_inner);
            if series.len() == LATENCY_SERIES_LEN {
                series.pop_front();
            }
            series.push_back(point);
        }
        for (second, last) in self.ring_second.iter().zip(&self.ring_last_second) {
            last.store(second.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        }
    }

    /// Everything the latency lab shows. `capacities` are the (inbound,
    /// outbound) ring sizes.
    #[must_use]
    pub fn lab(&self, capacities: (usize, usize)) -> LatencyLab {
        let (window, window_index, cumulative) = {
            let t = self.refresh();
            (
                histogram(&t.rolling.last),
                t.rolling.last_index(),
                histogram(&t.cumulative),
            )
        };
        let series = self
            .series
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        let ring = |i: usize, capacity: usize| RingOccupancy {
            capacity,
            peak_1s: self.ring_last_second[i].load(Ordering::Relaxed),
            high_water: self.ring_high_water[i].load(Ordering::Relaxed),
        };
        LatencyLab {
            buckets_per_octave: LATENCY_BUCKETS_PER_OCTAVE,
            window_s: ROLLING_WINDOW.as_secs(),
            window,
            window_index,
            started_ms: self.started_ms,
            cumulative,
            series,
            rings: Rings {
                inbound: ring(0, capacities.0),
                outbound: ring(1, capacities.1),
            },
            orders_per_sec: self.orders_per_sec(),
        }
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
            // Feed the rolling window even when nobody reads `/stats`, and
            // close this second for the latency lab.
            self.close_second();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_five_per_octave() {
        assert_eq!(bucket_index(1), 0);
        assert_eq!(bucket_index(2), 5);
        assert_eq!(bucket_index(1024), 50);
        assert_eq!(bucket_index(1023), 49);
        for i in 0..150 {
            let lo = bucket_edge_us(i) * 1000.0;
            // The first whole nanosecond at or above the edge lands in bucket i.
            let first = lo.ceil() as u64;
            if (first as f64) < bucket_edge_us(i + 1) * 1000.0 {
                assert_eq!(bucket_index(first), i, "edge of bucket {i}");
            }
        }
    }

    #[test]
    fn lab_histogram_ladder_and_series_agree() {
        let stats = Stats::new();
        let samples: Vec<Sample> = (1..=1000).map(sample).collect();
        stats.record(&samples);
        stats.inbound_occupancy(7);
        stats.outbound_occupancy(3);
        stats.close_second();
        let lab = stats.lab((16, 32));
        let h = &lab.cumulative;
        assert_eq!(h.count, 1000);
        assert_eq!(h.buckets.iter().map(|b| b.count).sum::<u64>(), 1000);
        assert!(h.buckets.windows(2).all(|w| w[0].index < w[1].index));
        for b in &h.buckets {
            assert!(b.lo_us < b.hi_us);
        }
        let labels: Vec<&str> = h.ladder.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["p50", "p90", "p99", "p99.9", "p99.99", "max"]);
        assert!(h.ladder.windows(2).all(|w| w[0].us <= w[1].us));
        assert!(h.ladder.windows(2).all(|w| w[0].slower >= w[1].slower));
        let p50 = &h.ladder[0];
        assert!((p50.us - 500.0).abs() < 2.0, "{p50:?}");
        assert!((490..=510).contains(&p50.slower), "{p50:?}");
        assert_eq!(h.ladder[5].slower, 0);
        assert_eq!(lab.series.len(), 1);
        assert_eq!(lab.series[0].count, 1000);
        assert_eq!(lab.rings.inbound.peak_1s, 7);
        assert_eq!(lab.rings.outbound.high_water, 3);
        assert_eq!(lab.rings.outbound.capacity, 32);

        // The next second is empty, and the ring peaks restart.
        stats.close_second();
        let lab = stats.lab((16, 32));
        assert_eq!(lab.series.len(), 2);
        assert_eq!(lab.series[1].count, 0);
        assert_eq!(lab.rings.inbound.peak_1s, 0);
        assert_eq!(lab.rings.inbound.high_water, 7);
        assert!(lab.window.ladder.is_empty() || lab.window.count > 0);
    }

    #[test]
    fn series_keeps_the_last_two_minutes() {
        let stats = Stats::new();
        for _ in 0..LATENCY_SERIES_LEN + 5 {
            stats.close_second();
        }
        assert_eq!(stats.lab((2, 2)).series.len(), LATENCY_SERIES_LEN);
    }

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
    fn rolling_window_numbers_each_completed_window() {
        let mut r = Rolling::new();
        let t0 = r.started;
        assert_eq!(r.last_index(), 0);
        r.rotate(t0 + ROLLING_WINDOW / 2);
        assert_eq!(r.last_index(), 0);
        r.rotate(t0 + ROLLING_WINDOW);
        assert_eq!(r.last_index(), 1);
        r.rotate(t0 + 2 * ROLLING_WINDOW + ROLLING_WINDOW / 3);
        assert_eq!(r.last_index(), 2);
        // Idle for eight whole windows: the numbering skips the windows nobody saw.
        r.rotate(t0 + 10 * ROLLING_WINDOW);
        assert_eq!(r.last_index(), 10);
        assert_eq!(Stats::new().lab((2, 2)).window_index, 0);
        let lab = Stats::new().lab((2, 2));
        assert!(lab.started_ms > 1_600_000_000_000, "{}", lab.started_ms);
    }

    #[test]
    fn rolling_window_keeps_boundaries_after_idle() {
        let mut r = Rolling::new();
        let t0 = r.started;
        // Idle for two and a half windows: the window containing t0+25 s is
        // [t0+20 s, t0+30 s), so t0+30 s starts the next one.
        r.rotate(t0 + 2 * ROLLING_WINDOW + ROLLING_WINDOW / 2);
        assert_eq!(r.last_index(), 2);
        assert_eq!(r.started, t0 + 2 * ROLLING_WINDOW);
        r.rotate(t0 + 3 * ROLLING_WINDOW);
        assert_eq!(r.last_index(), 3);
        assert_eq!(r.started, t0 + 3 * ROLLING_WINDOW);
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

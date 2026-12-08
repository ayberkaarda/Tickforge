//! Throughput counter and the gateway round-trip latency histogram.
//!
//! Latency is measured per command from t0, stamped when the gateway accepts
//! it (validated, about to be queued for the bridge), to t1, when the bridge has
//! received the last engine event the command produced. It therefore covers the
//! command queue, the inbound ring, matching, the outbound ring and the bridge's
//! event handling, but not the client's socket or the report's trip back.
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

use crate::protocol::LatencyStats;

/// Shared counters; the bridge writes, `/stats` reads.
#[derive(Debug)]
pub struct Stats {
    histogram: Mutex<Histogram<u64>>,
    commands: AtomicU64,
    rate_milli: AtomicU64,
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
            histogram: Mutex::new(
                Histogram::new_with_bounds(1, Self::MAX_NANOS, 3).expect("valid histogram bounds"),
            ),
            commands: AtomicU64::new(0),
            rate_milli: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
            md_subscribers: AtomicUsize::new(0),
        }
    }

    /// Counts a command handed to the engine.
    pub(crate) fn command_sent(&self) {
        self.commands.fetch_add(1, Ordering::Relaxed);
    }

    /// Records the round trips of completed commands (one lock per batch).
    pub(crate) fn record<I: IntoIterator<Item = Duration>>(&self, samples: I) {
        let mut h = self
            .histogram
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for d in samples {
            let nanos = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
            h.saturating_record(nanos.clamp(1, Self::MAX_NANOS));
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

    /// Percentiles in microseconds.
    #[must_use]
    pub fn latency(&self) -> LatencyStats {
        let h = self
            .histogram
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let us = |nanos: u64| nanos as f64 / 1000.0;
        LatencyStats {
            count: h.len(),
            p50_us: us(h.value_at_quantile(0.50)),
            p99_us: us(h.value_at_quantile(0.99)),
            p999_us: us(h.value_at_quantile(0.999)),
            max_us: us(h.max()),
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_reported_in_microseconds() {
        let s = Stats::new();
        s.record((1..=1000).map(Duration::from_micros));
        let l = s.latency();
        assert_eq!(l.count, 1000);
        assert!((l.p50_us - 500.0).abs() < 2.0, "{l:?}");
        assert!((l.max_us - 1000.0).abs() < 2.0, "{l:?}");
        assert!(l.p50_us <= l.p99_us && l.p99_us <= l.p999_us && l.p999_us <= l.max_us);
    }
}

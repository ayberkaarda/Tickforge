//! Bot settings, read from the environment.

use std::time::Duration;

/// Connections the gateway accepts from one IP (`max_connections_per_ip`)
/// minus a margin; every bot and the market-data feed use one socket each.
pub const MAX_SOCKETS: usize = 60;
/// Messages per second the swarm may send in total: below the gateway's
/// per-IP bucket (20,000/s) with room for the web terminal.
pub const MAX_TARGET_OPS: f64 = 15_000.0;
/// Messages per second one bot may send: the gateway's per-connection bucket
/// (`rate_per_sec`, 5,000/s) with headroom.
pub const MAX_PER_CONNECTION_OPS: f64 = 4_000.0;
/// Bounds of the whale's mean sweep interval.
pub const WHALE_INTERVAL_RANGE: (Duration, Duration) =
    (Duration::from_secs(1), Duration::from_secs(24 * 3600));
/// Bounds of the summary log interval.
pub const LOG_INTERVAL_RANGE: (Duration, Duration) =
    (Duration::from_secs(1), Duration::from_secs(24 * 3600));
/// Shortest fair-value step.
pub const MIN_FAIR_STEP: Duration = Duration::from_millis(10);

/// Swarm settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Gateway base URL, `ws://host:port` (an `http://` URL is converted).
    pub gateway_url: String,
    pub makers: usize,
    pub takers: usize,
    pub whale: bool,
    /// Messages per second the whole swarm aims for (new + amend + cancel).
    pub target_ops: f64,
    /// Seed of every random choice (fair value, sizes, arrivals, strategy parameters).
    pub seed: u64,
    /// Fair value at start and anchor of the random walk, in ticks.
    pub start_price: i64,
    /// Levels per side for each maker.
    pub levels: usize,
    /// How often the fair value moves.
    pub fair_step: Duration,
    /// Standard deviation of one fair-value step, in ticks.
    pub fair_sigma: f64,
    /// Mean time between whale sweeps.
    pub whale_interval: Duration,
    /// Every how often each bot's inventory and PnL is logged.
    pub log_interval: Duration,
    /// Conflation of the market-data subscription.
    pub md_conflate_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gateway_url: "ws://127.0.0.1:8080".into(),
            makers: 4,
            takers: 4,
            whale: true,
            target_ops: 500.0,
            seed: 42,
            start_price: 10_000,
            levels: 6,
            fair_step: Duration::from_millis(250),
            fair_sigma: 0.6,
            whale_interval: Duration::from_secs(20),
            log_interval: Duration::from_secs(10),
            md_conflate_ms: 50,
        }
    }
}

impl Config {
    /// Reads `TICKFORGE_GATEWAY_URL` and `TICKFORGE_BOTS_*` from the environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Builds a config from a key lookup; invalid values keep the default (with a warning).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut c = Self::default();
        fn parse<T: std::str::FromStr>(key: &str, raw: Option<String>, into: &mut T) {
            if let Some(raw) = raw {
                match raw.trim().parse() {
                    Ok(v) => *into = v,
                    Err(_) => tracing::warn!(key, value = %raw, "invalid value, using default"),
                }
            }
        }
        if let Some(url) = get("TICKFORGE_GATEWAY_URL") {
            match ws_base(&url) {
                Ok(u) => c.gateway_url = u,
                Err(e) => tracing::warn!(value = %url, error = %e, "invalid gateway URL"),
            }
        }
        let k = "TICKFORGE_BOTS_MAKERS";
        parse(k, get(k), &mut c.makers);
        let k = "TICKFORGE_BOTS_TAKERS";
        parse(k, get(k), &mut c.takers);
        let k = "TICKFORGE_BOTS_WHALE";
        if let Some(v) = get(k) {
            c.whale = !matches!(v.trim(), "0" | "false" | "no" | "off");
        }
        let k = "TICKFORGE_BOTS_TARGET_OPS";
        parse(k, get(k), &mut c.target_ops);
        let k = "TICKFORGE_BOTS_SEED";
        parse(k, get(k), &mut c.seed);
        let k = "TICKFORGE_BOTS_START_PRICE";
        parse(k, get(k), &mut c.start_price);
        let k = "TICKFORGE_BOTS_LEVELS";
        parse(k, get(k), &mut c.levels);
        let k = "TICKFORGE_BOTS_WHALE_INTERVAL_S";
        let mut secs = c.whale_interval.as_secs_f64();
        parse(k, get(k), &mut secs);
        c.whale_interval = secs_or(secs, c.whale_interval, WHALE_INTERVAL_RANGE);
        let k = "TICKFORGE_BOTS_LOG_INTERVAL_S";
        let mut secs = c.log_interval.as_secs_f64();
        parse(k, get(k), &mut secs);
        c.log_interval = secs_or(secs, c.log_interval, LOG_INTERVAL_RANGE);
        c.clamped()
    }

    /// Brings every value into the range the gateway's limits allow.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        let whale = usize::from(self.whale);
        // One socket per bot plus the market-data feed.
        let budget = MAX_SOCKETS - 1 - whale;
        let wanted = self.makers.saturating_add(self.takers);
        if wanted > budget {
            tracing::warn!(
                makers = self.makers,
                takers = self.takers,
                max = budget,
                "too many bots for the per-IP connection limit, scaling down"
            );
            let total = wanted as f64;
            self.makers = ((self.makers as f64 / total) * budget as f64).floor() as usize;
            self.takers = budget - self.makers;
        }
        if !(self.target_ops.is_finite() && self.target_ops > 0.0) {
            self.target_ops = Self::default().target_ops;
        }
        if self.target_ops > MAX_TARGET_OPS {
            tracing::warn!(
                target_ops = self.target_ops,
                max = MAX_TARGET_OPS,
                "target rate above the gateway's per-IP limit, capping"
            );
            self.target_ops = MAX_TARGET_OPS;
        }
        self.levels = self.levels.clamp(1, 50);
        self.whale_interval = self
            .whale_interval
            .clamp(WHALE_INTERVAL_RANGE.0, WHALE_INTERVAL_RANGE.1);
        self.log_interval = self
            .log_interval
            .clamp(LOG_INTERVAL_RANGE.0, LOG_INTERVAL_RANGE.1);
        self.fair_step = self.fair_step.max(MIN_FAIR_STEP);
        if !(self.fair_sigma.is_finite() && self.fair_sigma >= 0.0) {
            self.fair_sigma = Self::default().fair_sigma;
        }
        self.md_conflate_ms = self.md_conflate_ms.clamp(10, 10_000);
        self.start_price = self.start_price.clamp(100, 1_000_000_000);
        self
    }

    /// Messages per second for each maker and each taker (arrival rate; a
    /// taker may also cancel each arrival, so it gets half the per-connection
    /// budget). Both stay under the gateway's per-connection limit.
    #[must_use]
    pub fn rates(&self) -> (f64, f64) {
        let (maker_share, taker_share) = match (self.makers, self.takers) {
            (0, _) => (0.0, 1.0),
            (_, 0) => (1.0, 0.0),
            _ => (0.65, 0.35),
        };
        let per_maker = self.target_ops * maker_share / self.makers.max(1) as f64;
        let per_taker = self.target_ops * taker_share / self.takers.max(1) as f64;
        (
            per_maker.min(MAX_PER_CONNECTION_OPS),
            per_taker.min(MAX_PER_CONNECTION_OPS / 2.0),
        )
    }
}

/// Seconds to a duration inside `range`; non-finite or non-positive values
/// keep `fallback`. Never panics.
fn secs_or(secs: f64, fallback: Duration, range: (Duration, Duration)) -> Duration {
    if !(secs.is_finite() && secs > 0.0) {
        return fallback;
    }
    let secs = secs.clamp(range.0.as_secs_f64(), range.1.as_secs_f64());
    Duration::try_from_secs_f64(secs).unwrap_or(fallback)
}

/// Normalises a gateway URL to `ws://host[:port]` without a trailing slash.
///
/// # Errors
/// If the scheme is not http, ws (or their TLS variants, which this build
/// does not support).
pub fn ws_base(url: &str) -> Result<String, String> {
    let url = url.trim();
    let rest = if let Some(r) = url.strip_prefix("http://") {
        r
    } else if let Some(r) = url.strip_prefix("ws://") {
        r
    } else if url.starts_with("https://") || url.starts_with("wss://") {
        return Err("TLS is not supported; use the plain http/ws address".into());
    } else if !url.contains("://") && !url.is_empty() {
        url
    } else {
        return Err("expected http://host:port or ws://host:port".into());
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err("missing host".into());
    }
    Ok(format!("ws://{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn from(pairs: &[(&str, &str)]) -> Config {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn url_is_normalised() {
        assert_eq!(
            ws_base("http://gateway:8080/").unwrap(),
            "ws://gateway:8080"
        );
        assert_eq!(ws_base("ws://127.0.0.1:9").unwrap(), "ws://127.0.0.1:9");
        assert_eq!(ws_base("localhost:8080").unwrap(), "ws://localhost:8080");
        assert!(ws_base("https://x").is_err());
        assert!(ws_base("ftp://x").is_err());
        assert!(ws_base("http://").is_err());
    }

    #[test]
    fn env_overrides_defaults_and_bad_values_are_ignored() {
        let c = from(&[
            ("TICKFORGE_GATEWAY_URL", "http://gateway:8080"),
            ("TICKFORGE_BOTS_MAKERS", "6"),
            ("TICKFORGE_BOTS_TAKERS", "oops"),
            ("TICKFORGE_BOTS_WHALE", "off"),
            ("TICKFORGE_BOTS_TARGET_OPS", "900"),
            ("TICKFORGE_BOTS_SEED", "7"),
            ("TICKFORGE_BOTS_WHALE_INTERVAL_S", "2.5"),
        ]);
        assert_eq!(c.gateway_url, "ws://gateway:8080");
        assert_eq!(c.makers, 6);
        assert_eq!(c.takers, Config::default().takers);
        assert!(!c.whale);
        assert!((c.target_ops - 900.0).abs() < 1e-9);
        assert_eq!(c.seed, 7);
        assert_eq!(c.whale_interval, Duration::from_millis(2500));
    }

    #[test]
    fn limits_are_respected() {
        let c = from(&[
            ("TICKFORGE_BOTS_MAKERS", "100"),
            ("TICKFORGE_BOTS_TAKERS", "100"),
            ("TICKFORGE_BOTS_TARGET_OPS", "1e9"),
        ]);
        assert!(c.makers + c.takers + usize::from(c.whale) < MAX_SOCKETS);
        assert!(c.makers > 0 && c.takers > 0);
        assert!(c.target_ops <= MAX_TARGET_OPS);
    }

    #[test]
    fn rates_split_the_target_between_makers_and_takers() {
        let c = Config {
            makers: 2,
            takers: 5,
            target_ops: 1000.0,
            ..Config::default()
        };
        let (m, t) = c.rates();
        assert!((m * 2.0 + t * 5.0 - 1000.0).abs() < 1e-6);
        assert!(m > t);
    }
}

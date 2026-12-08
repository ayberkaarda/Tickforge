//! Edge cases of the configuration: values that pass parsing and clamping
//! but break the gateway's limits or the runtime.

use std::collections::HashMap;
use std::panic;
use std::time::Duration;

use bots::Config;

/// `rate_per_sec` of one gateway connection (PROTOCOL.md section 6).
const PER_CONNECTION_RATE: f64 = 5000.0;

fn from(pairs: &[(&str, &str)]) -> Config {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    Config::from_lookup(|k| map.get(k).cloned())
}

#[test]
fn per_bot_rate_stays_under_the_per_connection_limit() {
    // Few bots and the maximum swarm rate: every bot owns one socket.
    let c = from(&[
        ("TICKFORGE_BOTS_MAKERS", "1"),
        ("TICKFORGE_BOTS_TAKERS", "1"),
        ("TICKFORGE_BOTS_TARGET_OPS", "15000"),
    ]);
    let (per_maker, per_taker) = c.rates();
    assert!(
        per_maker <= PER_CONNECTION_RATE,
        "maker rate {per_maker}/s exceeds the per-connection limit"
    );
    assert!(
        per_taker <= PER_CONNECTION_RATE,
        "taker rate {per_taker}/s exceeds the per-connection limit"
    );
}

#[test]
fn tiny_intervals_do_not_become_zero() {
    let c = from(&[
        ("TICKFORGE_BOTS_LOG_INTERVAL_S", "1e-12"),
        ("TICKFORGE_BOTS_WHALE_INTERVAL_S", "1e-12"),
    ]);
    // tokio::time::interval panics on a zero period.
    assert!(!c.log_interval.is_zero(), "log interval is zero");
    assert!(
        c.whale_interval >= Duration::from_millis(1),
        "whale interval {:?}",
        c.whale_interval
    );
}

#[test]
fn huge_interval_does_not_panic() {
    let res = panic::catch_unwind(|| from(&[("TICKFORGE_BOTS_WHALE_INTERVAL_S", "1e20")]));
    assert!(res.is_ok(), "parsing a huge whale interval panicked");
}

#[test]
fn huge_bot_counts_do_not_overflow() {
    let max = usize::MAX.to_string();
    let res = panic::catch_unwind(|| {
        from(&[
            ("TICKFORGE_BOTS_MAKERS", max.as_str()),
            ("TICKFORGE_BOTS_TAKERS", "2"),
        ])
    });
    let c = res.expect("clamping huge bot counts panicked");
    assert!(c.makers + c.takers < bots::config::MAX_SOCKETS);
}

#[test]
fn defaults_are_within_limits() {
    let c = from(&[]);
    let (per_maker, per_taker) = c.rates();
    assert!(per_maker <= PER_CONNECTION_RATE && per_taker <= PER_CONNECTION_RATE);
    assert!(!c.log_interval.is_zero() && !c.whale_interval.is_zero());
}

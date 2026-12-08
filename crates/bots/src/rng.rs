//! Small seeded random source and the samplers the bots need.
//!
//! A self-contained SplitMix64 generator keeps runs reproducible from a seed
//! without depending on the stream layout of an external crate.

use std::time::Duration;

/// SplitMix64: fast, seedable, good enough statistically for simulation.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// An independent stream for bot number `stream` under the run seed.
    #[must_use]
    pub fn derive(seed: u64, stream: u64) -> Self {
        let mut mixer = Self::new(seed ^ stream.wrapping_add(1).wrapping_mul(GOLDEN));
        Self::new(mixer.next_u64())
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(GOLDEN);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// Uniform integer in `lo..=hi`.
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        debug_assert!(lo <= hi);
        let span = (hi - lo) as u64 + 1;
        lo + (self.next_u64() % span) as i64
    }

    /// Uniform float in `[lo, hi)`.
    pub fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }

    /// `true` with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    /// Exponential with the given rate (mean `1 / rate`).
    pub fn exp(&mut self, rate: f64) -> f64 {
        // 1 - u is in (0, 1], so the log is finite.
        -(1.0 - self.unit()).ln() / rate
    }

    /// Standard normal (Box-Muller).
    pub fn normal(&mut self) -> f64 {
        let u1 = 1.0 - self.unit();
        let u2 = self.unit();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Arrival times of a Poisson process: exponential gaps with mean `1 / rate`.
#[derive(Debug, Clone, Copy)]
pub struct Poisson {
    rate: f64,
}

impl Poisson {
    /// `rate` events per second; must be positive.
    #[must_use]
    pub fn new(rate: f64) -> Self {
        assert!(rate > 0.0 && rate.is_finite(), "rate must be positive");
        Self { rate }
    }

    #[must_use]
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Gap until the next arrival.
    pub fn next_gap(&self, rng: &mut Rng) -> Duration {
        Duration::from_secs_f64(rng.exp(self.rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_stream_different_streams_differ() {
        let a: Vec<u64> = (0..8).map(|_| Rng::derive(42, 3).next_u64()).collect();
        assert!(a.windows(2).all(|w| w[0] == w[1]));
        let mut x = Rng::derive(42, 3);
        let mut y = Rng::derive(42, 4);
        let xs: Vec<u64> = (0..8).map(|_| x.next_u64()).collect();
        let ys: Vec<u64> = (0..8).map(|_| y.next_u64()).collect();
        assert_ne!(xs, ys);
    }

    #[test]
    fn range_and_unit_stay_in_bounds() {
        let mut rng = Rng::new(1);
        for _ in 0..10_000 {
            let v = rng.range(-3, 5);
            assert!((-3..=5).contains(&v));
            let u = rng.unit();
            assert!((0.0..1.0).contains(&u));
        }
        let mut seen = [false; 9];
        for _ in 0..1_000 {
            seen[(rng.range(-3, 5) + 3) as usize] = true;
        }
        assert!(seen.iter().all(|&s| s), "every value is reachable");
    }

    #[test]
    fn poisson_gaps_have_exponential_mean_and_variance() {
        let mut rng = Rng::new(7);
        let p = Poisson::new(50.0);
        let n = 200_000;
        let gaps: Vec<f64> = (0..n).map(|_| p.next_gap(&mut rng).as_secs_f64()).collect();
        let mean = gaps.iter().sum::<f64>() / n as f64;
        let var = gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / n as f64;
        assert!((mean - 0.02).abs() < 0.02 * 0.02, "mean {mean}");
        assert!((var - 0.0004).abs() < 0.0004 * 0.05, "variance {var}");
        assert!(gaps.iter().all(|&g| g >= 0.0));
    }

    #[test]
    fn poisson_counts_per_window_have_mean_equal_to_variance() {
        // Counts in unit windows of a Poisson process with rate 20 are
        // Poisson(20): mean and variance both 20.
        let mut rng = Rng::new(11);
        let p = Poisson::new(20.0);
        let windows = 20_000usize;
        let mut counts = vec![0u32; windows];
        let mut t = 0.0;
        loop {
            t += p.next_gap(&mut rng).as_secs_f64();
            let w = t as usize;
            if w >= windows {
                break;
            }
            counts[w] += 1;
        }
        let mean = counts.iter().map(|&c| f64::from(c)).sum::<f64>() / windows as f64;
        let var = counts
            .iter()
            .map(|&c| (f64::from(c) - mean).powi(2))
            .sum::<f64>()
            / windows as f64;
        assert!((mean - 20.0).abs() < 0.2, "mean {mean}");
        assert!((var - 20.0).abs() < 1.0, "variance {var}");
    }

    #[test]
    fn normal_is_centred_with_unit_variance() {
        let mut rng = Rng::new(3);
        let n = 100_000;
        let xs: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
        let mean = xs.iter().sum::<f64>() / n as f64;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        assert!(mean.abs() < 0.02, "mean {mean}");
        assert!((var - 1.0).abs() < 0.03, "variance {var}");
    }
}

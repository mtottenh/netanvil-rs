use std::time::{Duration, Instant};

use rand::rngs::SmallRng;
use rand::SeedableRng;
use rand_distr::{Distribution, Exp1};

use netanvil_types::{NextRequest, RequestScheduler};

use super::pacer::{GapSource, Pacer};

struct ExponentialGaps {
    rng: SmallRng,
}

impl GapSource for ExponentialGaps {
    fn next_gap(&mut self) -> f64 {
        Exp1.sample(&mut self.rng)
    }
}

/// Scheduler that generates requests following a Poisson process.
///
/// Inter-arrival times, including the wait for the first request, are
/// exponentially distributed with mean 1/rate. This models realistic
/// independent user arrivals — the standard assumption in queuing theory.
///
/// A rate of 0 pauses the schedule until the rate changes. Invalid rates (NaN,
/// infinite, negative) are ignored with a warning.
pub struct PoissonScheduler {
    pacer: Pacer<ExponentialGaps>,
}

impl PoissonScheduler {
    pub fn new(rps: f64, start_time: Instant, duration: Option<Duration>) -> Self {
        Self::from_rng(rps, start_time, duration, SmallRng::from_entropy())
    }

    /// Create with a fixed seed for deterministic replay.
    pub fn with_seed(rps: f64, start_time: Instant, duration: Option<Duration>, seed: u64) -> Self {
        Self::from_rng(rps, start_time, duration, SmallRng::seed_from_u64(seed))
    }

    /// Create the scheduler of one worker among several sharing a test seed.
    ///
    /// Each worker gets its own random stream. Superposed independent Poisson
    /// processes are again Poisson; identical ones would be synchronized bursts.
    pub fn for_worker(
        rps: f64,
        start_time: Instant,
        duration: Option<Duration>,
        seed: u64,
        worker: usize,
    ) -> Self {
        Self::with_seed(rps, start_time, duration, worker_seed(seed, worker))
    }

    fn from_rng(rps: f64, start: Instant, duration: Option<Duration>, rng: SmallRng) -> Self {
        let mut gaps = ExponentialGaps { rng };
        let first_gap = gaps.next_gap();
        Self {
            pacer: Pacer::new(rps, start, duration, first_gap, gaps),
        }
    }
}

impl RequestScheduler for PoissonScheduler {
    fn peek(&self) -> NextRequest {
        self.pacer.peek()
    }

    fn next_request_time(&mut self) -> Option<Instant> {
        self.pacer.advance()
    }

    fn update_rate(&mut self, rps: f64, now: Instant) {
        self.pacer.update_rate(rps, now);
    }

    fn skip_overdue(&mut self, now: Instant) -> u64 {
        self.pacer.skip_overdue(now)
    }
}

/// SplitMix64 finalizer over (seed, worker): neighbouring inputs give
/// unrelated outputs, and the mapping is stable across runs.
fn worker_seed(seed: u64, worker: usize) -> u64 {
    let mut z = seed.wrapping_add((worker as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

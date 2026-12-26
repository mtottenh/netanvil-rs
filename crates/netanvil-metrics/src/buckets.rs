//! Latencies the way Prometheus wants them.

use hdrhistogram::iterators::IterationValue;
use hdrhistogram::Histogram;

/// Upper bounds in nanoseconds: 0.1 ms to 30 s.
const BOUNDS_NS: [u64; 16] = [
    100_000,
    250_000,
    500_000,
    1_000_000,
    5_000_000,
    10_000_000,
    25_000_000,
    50_000_000,
    100_000_000,
    250_000_000,
    500_000_000,
    1_000_000_000,
    2_500_000_000,
    5_000_000_000,
    10_000_000_000,
    30_000_000_000,
];

/// How many latencies are in each bucket, and what all of them add up to. Those of
/// several nodes can be added without their histograms.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LatencyBuckets {
    /// At most as long as each bound.
    counts: [u64; BOUNDS_NS.len()],
    count: u64,
    /// Accurate to the resolution of the histogram, 0.1%. A whole number, so that it is the
    /// same in whatever order the parts are added and taken away.
    sum_ns: u128,
}

impl LatencyBuckets {
    pub fn of(latencies: &Histogram<u64>) -> Self {
        let in_total = |all: IterationValue<u64>| {
            let latency = latencies.median_equivalent(all.value_iterated_to());
            u128::from(latency) * u128::from(all.count_at_value())
        };
        Self {
            counts: BOUNDS_NS.map(|bound| latencies.count_between(0, bound)),
            count: latencies.len(),
            sum_ns: latencies.iter_recorded().map(in_total).sum(),
        }
    }

    pub fn add(&mut self, other: &Self) {
        for (sum, more) in self.counts.iter_mut().zip(other.counts) {
            *sum += more;
        }
        self.count += other.count;
        self.sum_ns += other.sum_ns;
    }

    /// What was added since `earlier`, a previous state of the same totals.
    pub fn since(&self, earlier: &Self) -> Self {
        let mut added = self.clone();
        for (sum, before) in added.counts.iter_mut().zip(earlier.counts) {
            *sum = sum.saturating_sub(before);
        }
        added.count = added.count.saturating_sub(earlier.count);
        added.sum_ns = added.sum_ns.saturating_sub(earlier.sum_ns);
        added
    }

    /// Upper bounds in seconds, each with the number of latencies up to it.
    pub fn cumulative(&self) -> impl Iterator<Item = (f64, u64)> + '_ {
        let bounds = BOUNDS_NS.iter().map(|&ns| ns as f64 / 1e9);
        bounds.zip(self.counts)
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn sum_secs(&self) -> f64 {
        self.sum_ns as f64 / 1e9
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::histogram::new_latency_histogram;

    #[test]
    fn buckets_are_cumulative_and_their_sum_adds_up_all_latencies() {
        let mut fast = new_latency_histogram();
        fast.record_n(200_000, 5).unwrap();
        fast.record_n(1_000_000, 9).unwrap();
        let mut slow = new_latency_histogram();
        slow.record_n(1_000_000_000, 1).unwrap();
        slow.record_n(100_000_000_000, 1).unwrap();
        let mut all = LatencyBuckets::of(&fast);
        all.add(&LatencyBuckets::of(&slow));

        let upto = |secs| all.cumulative().find(|(le, _)| *le == secs).unwrap().1;
        assert_eq!([0.0001, 0.00025, 0.5].map(upto), [0, 5, 14]);
        assert_eq!((upto(2.5), upto(30.0), all.count()), (15, 15, 16));
        let sum = all.sum_secs();
        assert!((sum / 101.01 - 1.0).abs() < 0.001, "{sum}");

        let added = all.since(&LatencyBuckets::of(&fast));
        let slow = LatencyBuckets::of(&slow);
        assert_eq!(added, slow);
    }

    /// A counter that falls looks like a restart to Prometheus.
    #[test]
    fn taking_the_warmup_away_leaves_exactly_the_rest() {
        let (mut warmup, mut rest) = (new_latency_histogram(), new_latency_histogram());
        for i in 0..2000 {
            warmup.record(1_234_567 * i + 1).unwrap();
            rest.record(98_765 * i + 1).unwrap();
        }
        let mut all = warmup.clone();
        all.add(&rest).unwrap();
        let measured = LatencyBuckets::of(&all).since(&LatencyBuckets::of(&warmup));
        assert_eq!(measured, LatencyBuckets::of(&rest));
    }
}

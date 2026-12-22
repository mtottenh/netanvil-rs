//! The histogram layouts shared by collectors and aggregates.

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use crate::AggregateMetrics;

/// Largest trackable latency: one hour in nanoseconds.
///
/// Response times include client-side queueing, so under overload they can grow
/// far beyond the request timeout.
pub const MAX_LATENCY_NS: u64 = 3_600_000_000_000;

/// Largest trackable response size: 1 GiB.
const MAX_RESPONSE_SIZE: u64 = 1_073_741_824;

/// An empty histogram for response times or service times in nanoseconds.
pub fn new_latency_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, MAX_LATENCY_NS, 3).expect("valid histogram params")
}

/// The distributions of response times and service times.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyHistograms {
    /// From the intended send time to completion.
    #[serde(with = "crate::encoding::base64_v2")]
    pub response_time: Histogram<u64>,
    /// From the start of execution to completion.
    #[serde(with = "crate::encoding::base64_v2")]
    pub service_time: Histogram<u64>,
}

impl Default for LatencyHistograms {
    fn default() -> Self {
        Self {
            response_time: new_latency_histogram(),
            service_time: new_latency_histogram(),
        }
    }
}

impl LatencyHistograms {
    /// Add all samples of `other`.
    pub fn merge(&mut self, other: &Self) {
        merge_saturating(&mut self.response_time, &other.response_time);
        merge_saturating(&mut self.service_time, &other.service_time);
    }

    /// Add everything measured in a window.
    pub fn add_window(&mut self, window: &AggregateMetrics) {
        merge_saturating(&mut self.response_time, window.histogram());
        merge_saturating(&mut self.service_time, window.service_time_histogram());
    }

    /// The samples added since `earlier`, a previous state of the same totals.
    /// `None` if it is not one: `earlier` has samples that this has not.
    pub fn since(&self, earlier: &Self) -> Option<Self> {
        let mut added = self.clone();
        added.response_time.subtract(&earlier.response_time).ok()?;
        added.service_time.subtract(&earlier.service_time).ok()?;
        Some(added)
    }
}

/// A quantile of a latency histogram. `None` without samples: an empty
/// histogram reports 0, which would read as an instant response.
pub fn quantile_ns(histogram: &Histogram<u64>, quantile: f64) -> Option<u64> {
    (!histogram.is_empty()).then(|| histogram.value_at_quantile(quantile))
}

/// An empty histogram for response sizes in bytes.
pub fn new_size_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, MAX_RESPONSE_SIZE, 3).expect("valid histogram params")
}

/// Add all samples of `source` to `target`, clamping values that `target`
/// cannot track. Returns how many samples were clamped.
pub(crate) fn merge_saturating(target: &mut Histogram<u64>, source: &Histogram<u64>) -> u64 {
    if target.add(source).is_ok() {
        return 0;
    }
    // Only possible if `source` was created with a wider range.
    let max = target.high();
    let mut clamped = 0;
    for bucket in source.iter_recorded() {
        let count = bucket.count_since_last_iteration();
        if bucket.value_iterated_to() > max {
            clamped += count;
        }
        target.saturating_record_n(bucket.value_iterated_to(), count);
    }
    clamped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_added_since_an_earlier_state() {
        let mut before = LatencyHistograms::default();
        before.response_time.record_n(1_000_000, 5).unwrap();
        let mut now = before.clone();
        now.response_time.record_n(9_000_000, 3).unwrap();
        now.service_time.record(4_000_000).unwrap();

        let added = now.since(&before).unwrap();
        assert_eq!(added.response_time.len(), 3);
        assert!(added.response_time.min() > 8_900_000);
        assert_eq!(added.service_time.len(), 1);
        assert!(before.since(&now).is_none());
    }

    #[test]
    fn merging_a_wider_histogram_clamps_and_counts() {
        let mut target = Histogram::<u64>::new_with_bounds(1, 1_000, 3).unwrap();
        let mut source = new_latency_histogram();
        source.record(10).unwrap();
        source.record_n(5_000_000, 3).unwrap();

        assert_eq!(merge_saturating(&mut target, &source), 3);
        assert_eq!(target.len(), 4);
        assert!(target.max() >= 1_000);
    }
}

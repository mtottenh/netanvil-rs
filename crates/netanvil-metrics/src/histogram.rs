//! The histogram layouts shared by collectors and aggregates.

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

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

    /// Remove all samples.
    pub fn reset(&mut self) {
        reset(&mut self.response_time);
        reset(&mut self.service_time);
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

/// Remove all samples. That writes to all counters, unless there is nothing to
/// remove.
pub(crate) fn reset(histogram: &mut Histogram<u64>) {
    if !histogram.is_empty() {
        histogram.reset();
    }
}

/// Add all samples of `source` to `target`, clamping values that `target`
/// cannot track. Returns how many samples were clamped.
pub(crate) fn merge_saturating(target: &mut Histogram<u64>, source: &Histogram<u64>) -> u64 {
    if spans_few_octaves(source) && fits(target, source) {
        add_used_range(target, source);
        return 0;
    }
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

/// Whether [`add_used_range`] is faster than [`Histogram::add`], which goes
/// through all counters, but needs less time for each. Both were equal at about
/// 10 of the 32 octaves of a latency histogram.
fn spans_few_octaves(histogram: &Histogram<u64>) -> bool {
    const FEW: u32 = 8;
    let octave = |value: u64| value.max(1).ilog2();
    histogram.is_empty() || octave(histogram.max()) - octave(histogram.min()) < FEW
}

/// Whether both group values in the same way, and `target` can track all of
/// those in `source`.
fn fits(target: &Histogram<u64>, source: &Histogram<u64>) -> bool {
    target.low() == source.low()
        && target.sigfig() == source.sigfig()
        && source.max() <= target.high()
}

/// [`Histogram::add`] for a source that [`fits`], but reads only the counters
/// between its smallest and its largest value.
fn add_used_range(target: &mut Histogram<u64>, source: &Histogram<u64>) {
    if source.is_empty() {
        return;
    }
    let (mut value, max) = (source.min(), source.max());
    while value <= max {
        // The distance of the counters only changes at powers of two.
        let step = source.equivalent_range(value);
        let octave_end = (value + 1).next_power_of_two();
        while value < octave_end && value <= max {
            let count = source.count_at(value);
            if count > 0 {
                target.record_n(value, count).expect("source fits");
            }
            value += step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wherever the values are, and whatever the target has already.
    #[test]
    fn adding_only_the_used_range_adds_everything() {
        let mut state = 1_u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut known = new_latency_histogram();
        let (mut few, mut many) = (0, 0);
        for round in 0..600 {
            let mut source = new_latency_histogram();
            // From one value to all octaves, from 0 to the highest one.
            let lowest = (1_u64 << (random() % 42)) - random() % 2;
            let octaves = random() % 42;
            for _ in 0..random() % 50 {
                let factor = 1 + (random() >> (63 - random() % (octaves + 1)));
                source.saturating_record_n(lowest.saturating_mul(factor), 1 + random() % 1000);
            }
            if round % 50 == 0 {
                source.saturating_record(u64::MAX);
                assert!(source.max() >= source.high());
            }
            if round % 3 == 0 {
                known.reset();
            }
            let mut expected = known.clone();
            expected.add(&source).unwrap();
            let mut target = known.clone();
            if fits(&target, &source) {
                add_used_range(&mut target, &source);
                assert_eq!(target, expected);
                assert_eq!(
                    (target.min(), target.max()),
                    (expected.min(), expected.max())
                );
            }
            match spans_few_octaves(&source) {
                true => few += 1,
                false => many += 1,
            }
            assert_eq!(merge_saturating(&mut known, &source), 0);
            assert_eq!(known, expected);
        }
        assert!(few > 50 && many > 50, "{few} {many}");
    }

    #[test]
    fn histograms_that_group_values_differently_are_not_mixed_up() {
        for (low, sigfig) in [(1, 2), (1000, 3)] {
            let mut source =
                Histogram::<u64>::new_with_bounds(low, MAX_LATENCY_NS, sigfig).unwrap();
            source.record_n(1_000_000, 7).unwrap();
            let mut target = new_latency_histogram();
            assert_eq!(merge_saturating(&mut target, &source), 0);
            assert_eq!(target.len(), 7);
            assert!(target.min().abs_diff(1_000_000) < 20_000);
        }
    }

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

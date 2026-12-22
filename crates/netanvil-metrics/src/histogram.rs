//! The histogram layouts shared by collectors and aggregates.

use hdrhistogram::Histogram;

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

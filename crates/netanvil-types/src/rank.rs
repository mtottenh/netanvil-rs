//! Which of the requests a percentile of the latency is, if some got no answer.

use crate::counts::Counts;
use crate::metrics::MetricsSummary;

/// The requests that a percentile of the latency is about.
///
/// This is the only place that decides on the rank, for the verdict on a test and
/// for the rate controllers. Which requests are of which kind is up to
/// [`Outcome::latency_evidence`](crate::Outcome::latency_evidence). Those that the
/// target turned down and those that were not issued are of neither, as they do
/// not show how long the others take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waited {
    /// Successful requests, whose latency was measured.
    pub answered: u64,
    /// Requests that waited in vain. They are slower than any that was answered.
    ///
    /// A request dropped at the in-flight limit is one of them: it would have had
    /// to wait behind all those that fill the limit.
    pub unanswered: u64,
}

impl Waited {
    /// `abandoned` requests had no outcome when the test ended.
    pub fn new(counts: &Counts, abandoned: u64) -> Self {
        Self {
            answered: counts.requests.saturating_sub(counts.errors),
            unanswered: counts
                .unanswered
                .saturating_add(counts.in_flight_drops)
                .saturating_add(abandoned),
        }
    }

    pub fn total(&self) -> u64 {
        self.answered.saturating_add(self.unanswered)
    }

    /// The quantile (0 to 1) of the answered requests that is the `quantile` of
    /// all. `None` if that is a request without an answer.
    ///
    /// For example, with 5 requests without an answer and 95 with one, the p95 of
    /// all is the slowest of those 95, not their p95.
    pub fn quantile_of_answered(&self, quantile: f64) -> Option<f64> {
        if self.unanswered == 0 {
            return Some(quantile);
        }
        // Percentiles such as 99.9 are not exact, and must not round up to the
        // next request.
        const ROUNDING: f64 = 1e-12;
        let rank = (self.total() as f64 * (quantile - ROUNDING))
            .ceil()
            .max(1.0);
        let answered = self.answered as f64;
        // From the middle, a histogram certainly rounds up to the same rank.
        (rank <= answered).then(|| (rank - 0.5) / answered)
    }
}

impl From<&MetricsSummary> for Waited {
    fn from(window: &MetricsSummary) -> Self {
        Self {
            answered: window.total_requests.saturating_sub(window.total_errors),
            unanswered: window
                .unanswered_count
                .saturating_add(window.in_flight_drops),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The number of the answered request that a histogram gives for `quantile`,
    /// counted from the fastest.
    fn rank(answered: u64, unanswered: u64, quantile: f64) -> Option<u64> {
        let waited = Waited {
            answered,
            unanswered,
        };
        let quantile = waited.quantile_of_answered(quantile)?;
        Some((quantile * answered as f64).ceil() as u64)
    }

    #[test]
    fn requests_without_an_answer_are_the_slowest() {
        for (answered, unanswered, quantile, expected) in [
            (100, 0, 0.95, Some(95)),
            // Up to 5% leave a p95, but it moves to the slowest.
            (99, 1, 0.95, Some(95)),
            (95, 5, 0.95, Some(95)),
            (94, 6, 0.95, None),
            (17_172, 828, 0.95, Some(17_100)),
            (999, 1, 0.999, Some(999)),
            (998, 2, 0.999, None),
            (99, 1, 1.0, None),
            (100, 0, 1.0, Some(100)),
            (99, 1, 1e-9, Some(1)),
            (0, 1, 0.5, None),
        ] {
            assert_eq!(
                rank(answered, unanswered, quantile),
                expected,
                "{answered} {unanswered} {quantile}"
            );
        }
    }

    #[test]
    fn no_rounding_moves_a_percentile() {
        for tenths in 1..1000_u64 {
            let percentile: f64 = format!("{}.{}", tenths / 10, tenths % 10).parse().unwrap();
            for thousands in [1, 7, 1_000_000] {
                // Exactly as many as are allowed.
                let answered = tenths * thousands;
                let unanswered = 1000 * thousands - answered;
                let rank = |answered, unanswered| rank(answered, unanswered, percentile / 100.0);
                assert_eq!(rank(answered, unanswered), Some(answered), "{percentile}");
                assert_eq!(rank(answered - 1, unanswered + 1), None, "{percentile}");
            }
        }
    }
}

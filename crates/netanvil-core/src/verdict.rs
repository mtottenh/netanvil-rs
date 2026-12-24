use netanvil_metrics::histogram::quantile_ns;
use netanvil_types::{Criterion, Measured, Verdict};

use crate::result::TestResult;

impl TestResult {
    /// Whether this result meets the criteria of its test.
    pub fn judge(&self, criteria: &[Criterion]) -> Verdict {
        let mut verdict = Verdict::new(
            criteria,
            &Measured {
                duration: self.duration,
                counts: self.counts,
                abandoned_requests: self.abandoned_requests,
                backpressure_drops: self.saturation.backpressure_drops,
                response_time: &|q| quantile_ns(&self.histograms.response_time, q),
                service_time: &|q| quantile_ns(&self.histograms.service_time, q),
            },
        );
        // Good values of another test than the one that was asked for prove nothing.
        verdict.passed &= self.incomplete.is_none();
        verdict.notes.extend(self.rate_warnings.iter().cloned());
        verdict
    }
}

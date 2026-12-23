use netanvil_metrics::histogram::quantile_ns;
use netanvil_types::{Criterion, Measured, Verdict};

use crate::result::TestResult;

impl TestResult {
    /// Whether this result meets the criteria of its test.
    pub fn judge(&self, criteria: &[Criterion]) -> Verdict {
        Verdict::new(
            criteria,
            &Measured {
                duration: self.duration,
                requests: self.total_requests,
                errors: self.total_errors,
                timeouts: self.timeouts,
                generator_errors: self.generator_errors,
                in_flight_drops: self.saturation.in_flight_drops,
                abandoned_requests: self.abandoned_requests,
                bytes_sent: self.total_bytes_sent,
                bytes_received: self.total_bytes_received,
                response_time: &|q| quantile_ns(&self.histograms.response_time, q),
                service_time: &|q| quantile_ns(&self.histograms.service_time, q),
            },
        )
    }
}

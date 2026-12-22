use std::time::{Duration, Instant};

use netanvil_types::{NextRequest, RequestScheduler};

use super::pacer::{GapSource, Pacer};

struct UnitGaps;

impl GapSource for UnitGaps {
    fn next_gap(&mut self) -> f64 {
        1.0
    }
}

/// Scheduler that generates requests at constant intervals.
///
/// Given a target rate of R requests/second, consecutive requests are 1/R
/// seconds apart. Intended times are derived from each other and never from
/// the actual dispatch time, so the schedule does not drift.
///
/// A rate of 0 pauses the schedule until the rate changes. Invalid rates (NaN,
/// infinite, negative) are ignored with a warning.
pub struct ConstantRateScheduler {
    pacer: Pacer<UnitGaps>,
}

impl ConstantRateScheduler {
    pub fn new(rps: f64, start_time: Instant, duration: Option<Duration>) -> Self {
        Self::with_phase(rps, start_time, duration, 0.0)
    }

    /// Delay the whole schedule by `phase` intervals (0.0 to 1.0).
    ///
    /// N workers sharing one aggregate rate use phases `i / N`, so that their
    /// combined output is evenly spaced instead of bursts of N requests.
    pub fn with_phase(
        rps: f64,
        start_time: Instant,
        duration: Option<Duration>,
        phase: f64,
    ) -> Self {
        Self {
            pacer: Pacer::new(rps, start_time, duration, phase, UnitGaps),
        }
    }
}

impl RequestScheduler for ConstantRateScheduler {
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

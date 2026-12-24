//! Whether requests pile up at the present rate.

use std::time::{Duration, Instant};

use netanvil_types::MetricsSummary;

use super::history::RateHistory;

/// Fewer answers than this part of the requests that were due are too few.
const KEEPING_UP: f64 = 0.8;
/// One window can be a pause of the target, which then catches up.
const MIN_WINDOWS: u32 = 2;

/// Windows in a row in which fewer requests were answered than were due.
///
/// Tells apart two reasons for a latency that rises after the rate was lowered.
/// A target that works on a queue from before answers more requests than are
/// new, or the queue would not get shorter. One that has become slower does not.
#[derive(Default)]
pub struct Shortfall {
    windows: u32,
    due: f64,
    done: f64,
    /// How long requests took before.
    latency: Duration,
}

impl Shortfall {
    /// A window ended `now`. Until then, requests took `latency`, plus the time
    /// until they are reported.
    pub fn observe(
        &mut self,
        summary: &MetricsSummary,
        history: &RateHistory,
        latency: Duration,
        now: Instant,
    ) {
        if self.windows == 0 {
            // Later values are part of the problem.
            self.latency = latency;
        }
        // Behind a long latency, the answers still show an earlier rate.
        let oldest = now.checked_sub(summary.window_duration.saturating_add(self.latency));
        let rate = oldest.and_then(|oldest| history.lowest_since(oldest));
        let due = rate.unwrap_or(0.0) * summary.window_duration.as_secs_f64();
        // Requests that were never sent did not get in line. Those that nobody
        // answered did, and a target that answers none does not get on.
        let answered = summary
            .total_requests
            .saturating_sub(summary.unanswered_count);
        let not_sent = summary.generator_errors as f64 + summary.in_flight_drops as f64;
        let done = answered as f64 + not_sent;
        if done >= KEEPING_UP * due {
            *self = Self::default();
            return;
        }
        self.windows += 1;
        self.due += due;
        self.done += done;
    }

    /// Whether this is neither a short pause nor chance.
    pub fn is_certain(&self) -> bool {
        self.windows >= MIN_WINDOWS && self.due - self.done >= 3.0 * self.due.sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    /// After how many windows of a second it is certain. The rates and the
    /// completions of the windows, after which the last ones go on.
    fn certain_after(rates: &[f64], done: &[u64], latency: Duration) -> Option<usize> {
        let mut now = Instant::now() + 100 * SEC;
        let mut history = RateHistory::default();
        let mut shortfall = Shortfall::default();
        (0..60).find_map(|i| {
            now += SEC;
            history.record(now, *rates.get(i).or(rates.last()).unwrap());
            let summary = MetricsSummary {
                total_requests: *done.get(i).or(done.last()).unwrap(),
                window_duration: SEC,
                ..Default::default()
            };
            // Whatever comes later must not matter.
            let latency = if i <= 2 { latency } else { 60 * SEC };
            shortfall.observe(&summary, &history, latency, now);
            shortfall.is_certain().then_some(i + 1)
        })
    }

    #[test]
    fn needs_two_windows_in_a_row_and_enough_requests() {
        assert_eq!(certain_after(&[200.0], &[10], Duration::ZERO), Some(2));
        assert_eq!(certain_after(&[200.0], &[150], Duration::ZERO), Some(2));
        assert_eq!(certain_after(&[200.0], &[165], Duration::ZERO), None);
        // A pause, whose requests complete in the next window.
        assert_eq!(certain_after(&[200.0], &[0, 400, 200], SEC), None);
        // One per second: 8 missing in a row can be chance, 9 cannot.
        assert_eq!(certain_after(&[1.0], &[0], Duration::ZERO), Some(9));
    }

    #[test]
    fn a_long_latency_shows_the_rate_before() {
        let rates = [50.0, 50.0, 200.0];
        let done = [50, 50, 50, 50, 50, 200];
        assert_eq!(certain_after(&rates, &done, Duration::ZERO), Some(4));
        let mut history = RateHistory::default();
        let (mut now, mut shortfall) = (Instant::now(), Shortfall::default());
        for i in 0..20 {
            now += SEC;
            history.record(now, *rates.get(i).unwrap_or(&200.0));
            let summary = MetricsSummary {
                total_requests: *done.get(i).unwrap_or(&200),
                window_duration: SEC,
                ..Default::default()
            };
            shortfall.observe(&summary, &history, 3 * SEC, now);
            assert!(!shortfall.is_certain(), "window {i}");
        }
    }

    #[test]
    fn requests_that_were_not_sent_are_not_missing_but_unanswered_ones_are() {
        for (unanswered, is_certain) in [(0, false), (100, true)] {
            let (mut now, mut history) = (Instant::now() + 100 * SEC, RateHistory::default());
            let mut shortfall = Shortfall::default();
            for _ in 0..5 {
                now += SEC;
                history.record(now, 200.0);
                let summary = MetricsSummary {
                    total_requests: 100,
                    in_flight_drops: 60,
                    generator_errors: 40,
                    unanswered_count: unanswered,
                    window_duration: SEC,
                    ..Default::default()
                };
                shortfall.observe(&summary, &history, Duration::ZERO, now);
            }
            assert_eq!(shortfall.is_certain(), is_certain);
        }
    }
}

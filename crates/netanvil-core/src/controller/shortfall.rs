//! Whether requests pile up at the present rate.

use std::time::{Duration, Instant};

use netanvil_types::MetricsSummary;

use super::history::RateHistory;

/// Fewer answers than this part of the requests that were due are too few.
const KEEPING_UP: f64 = 0.8;
/// One window can be a pause of the target, which then catches up.
const MIN_WINDOWS: u32 = 2;

/// Windows in a row in which fewer requests succeeded than were due.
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
        // Only success is progress. A target that is overloaded can be quick to
        // reject requests, and at the in-flight limit they are not even sent. With
        // an old queue that gets shorter, there is soon room for new ones. Without
        // the generator, on the other hand, nothing was due.
        let failed = summary.total_errors.max(summary.unanswered_count);
        let answered = summary.total_requests.saturating_sub(failed);
        let done = answered as f64 + summary.generator_errors as f64;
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
    fn only_success_is_progress() {
        let certain = |summary: MetricsSummary| {
            let (mut now, mut history) = (Instant::now() + 100 * SEC, RateHistory::default());
            let mut shortfall = Shortfall::default();
            for _ in 0..5 {
                now += SEC;
                history.record(now, 200.0);
                shortfall.observe(&summary, &history, Duration::ZERO, now);
            }
            shortfall.is_certain()
        };
        let answered = |total_requests| MetricsSummary {
            total_requests,
            window_duration: SEC,
            ..Default::default()
        };
        assert!(!certain(answered(200)));
        for (is_certain, summary) in [
            (
                true,
                MetricsSummary {
                    total_errors: 100,
                    ..answered(200)
                },
            ),
            (
                true,
                MetricsSummary {
                    unanswered_count: 100,
                    ..answered(200)
                },
            ),
            (
                true,
                MetricsSummary {
                    in_flight_drops: 100,
                    ..answered(100)
                },
            ),
            // Those were never due.
            (
                false,
                MetricsSummary {
                    generator_errors: 100,
                    ..answered(100)
                },
            ),
        ] {
            assert_eq!(certain(summary.clone()), is_certain, "{summary:?}");
        }
    }
}
